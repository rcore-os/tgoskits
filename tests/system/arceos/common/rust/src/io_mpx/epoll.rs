//! `epoll` smoke test.
//!
//! Drives the full `epoll` round trip that async runtimes rely on: register an
//! `eventfd` with `epoll_ctl(EPOLL_CTL_ADD)`, write to it, observe `EPOLLIN`
//! from `epoll_wait`, drain it, and remove the watch. Also covers the error
//! paths (`EINVAL` for bad creation flags / non-epoll fds, `EEXIST` for a
//! duplicate add).
//!
//! The `EpollEvent` layout matches the Linux `struct epoll_event` ABI: on
//! x86_64 the `data` field is packed to offset 4 (12-byte struct), elsewhere
//! it is naturally aligned (16-byte struct). `epoll_wait` is always called
//! with `timeout = 0` so the test never blocks in the cooperative scheduler.

use std::{
    fs::File,
    os::fd::{AsRawFd, FromRawFd, IntoRawFd},
    println,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ax_runtime::task::thread::ThreadState;
use libc::{EFD_NONBLOCK, EPOLL_CLOEXEC};

use super::syscalls::{self, EpollEvent, assert_errno};
const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLOUT: u32 = libc::EPOLLOUT as u32;
use libc::{EEXIST, EINVAL, EPOLL_CTL_ADD, EPOLL_CTL_DEL};

/// Opaque token carried through `epoll_event.data` to prove passthrough.
const DATA_TOKEN: u64 = 0xdead_beef;

pub fn run() -> crate::TestResult {
    test_create_rejects_unknown_flags();
    test_eventfd_roundtrip_via_epoll();
    test_epoll_ctl_on_non_epoll_fd_is_einval();
    test_full_counter_writability_via_epoll();
    println!("io_mpx: epoll smoke test OK");
    Ok(())
}

fn test_create_rejects_unknown_flags() {
    assert_errno(
        syscalls::epoll_create1(1),
        EINVAL,
        "epoll_create1 with an unknown flag",
    );
    let epfd = syscalls::epoll_create1(EPOLL_CLOEXEC).expect("epoll_create1(EPOLL_CLOEXEC) failed");
    assert!(
        epfd.as_raw_fd() >= 0,
        "epoll_create1(EPOLL_CLOEXEC) returned an invalid fd"
    );
}

fn test_eventfd_roundtrip_via_epoll() {
    let epfd = syscalls::epoll_create1(0).expect("epoll_create1(0) failed");
    let fd = syscalls::eventfd(0, EFD_NONBLOCK).expect("eventfd failed");

    let mut interest = EpollEvent {
        events: EPOLLIN,
        u64: DATA_TOKEN,
    };
    syscalls::epoll_ctl(&epfd, EPOLL_CTL_ADD, &fd, Some(&mut interest))
        .expect("epoll_ctl ADD failed");

    let mut ready = [EpollEvent { events: 0, u64: 0 }; 4];
    assert_eq!(
        syscalls::epoll_wait(&epfd, &mut ready, 0).unwrap(),
        0,
        "no event must be reported before any write"
    );

    assert_eq!(
        syscalls::write_u64(&fd, 1).unwrap(),
        8,
        "waking write to eventfd must return 8"
    );
    let n = syscalls::epoll_wait(&epfd, &mut ready, 0).expect("epoll_wait failed");
    assert_eq!(n, 1, "epoll must report the readable eventfd");
    assert_ne!(
        ready[0].events & EPOLLIN,
        0,
        "reported event must carry EPOLLIN"
    );
    assert_eq!(
        { ready[0].u64 },
        DATA_TOKEN,
        "epoll_event.data must round-trip the registered value"
    );

    assert_eq!(
        syscalls::read_u64(&fd).unwrap(),
        1,
        "draining read must return the written value"
    );
    assert_eq!(
        syscalls::epoll_wait(&epfd, &mut ready, 0).unwrap(),
        0,
        "no event must be reported after the counter is drained"
    );

    assert_errno(
        syscalls::epoll_ctl(&epfd, EPOLL_CTL_ADD, &fd, Some(&mut interest)),
        EEXIST,
        "duplicate epoll_ctl ADD",
    );

    syscalls::epoll_ctl(&epfd, EPOLL_CTL_DEL, &fd, None).expect("epoll_ctl DEL failed");
    assert_eq!(
        syscalls::epoll_wait(&epfd, &mut ready, 0).unwrap(),
        0,
        "no event must be reported after DEL"
    );

    check_replaced_watch(&epfd, fd);
}

/// Keep the original watch alive first by an alias, then solely by a poll
/// registration. A wake must rescan the replacement, not the pinned file.
fn check_replaced_watch(epfd: &File, original: File) {
    let target = original.try_clone().unwrap();
    let replacement = syscalls::eventfd(1, EFD_NONBLOCK).unwrap();
    let wake = syscalls::eventfd(0, EFD_NONBLOCK).unwrap();
    let mut interest = EpollEvent {
        events: EPOLLIN,
        u64: DATA_TOKEN,
    };
    syscalls::epoll_ctl(epfd, EPOLL_CTL_ADD, &target, Some(&mut interest)).unwrap();
    assert_eq!(syscalls::write_u64(&original, u64::MAX - 1).unwrap(), 8);
    let slot = target.as_raw_fd();
    // SAFETY: the live target owns this slot. Self-dup must preserve CLOEXEC.
    unsafe {
        assert_eq!(libc::dup2(slot, slot), slot);
        assert_eq!(libc::fcntl(slot, libc::F_GETFD), libc::FD_CLOEXEC);
    }

    let wake_fd = wake.as_raw_fd();
    let polling = Arc::new(AtomicBool::new(false));
    let entered = polling.clone();
    let worker = ax_runtime::thread::builder("poll-last-reference".into())
        .spawn(move || {
            let mut fds = [
                libc::pollfd {
                    fd: slot,
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            entered.store(true, Ordering::Release);
            // SAFETY: poll borrows the two initialized entries until return.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 30_000) };
            assert_eq!(n, 2, "poll must recheck the replaced descriptor");
            assert_eq!(fds[0].revents, libc::POLLOUT);
            assert_eq!(fds[1].revents, libc::POLLIN);
        })
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(5);
    while !polling.load(Ordering::Acquire) || worker.state() != ThreadState::Blocked {
        assert!(
            Instant::now() < limit,
            "poll did not block on the full counter"
        );
        std::thread::yield_now();
    }

    let slot = target.into_raw_fd();
    // SAFETY: transfer exclusive ownership of the slot through dup2. On
    // failure it still refers to the original and must also be closed.
    let replaced = unsafe { libc::dup2(replacement.as_raw_fd(), slot) };
    // SAFETY: the slot remains open on both paths and has no other owner.
    let target = unsafe { File::from_raw_fd(slot) };
    assert_eq!(replaced, slot);
    // SAFETY: F_GETFD reads the new descriptor's scalar flags.
    assert_eq!(unsafe { libc::fcntl(slot, libc::F_GETFD) }, 0);
    assert_errno(
        syscalls::epoll_ctl(epfd, EPOLL_CTL_DEL, &target, None),
        libc::ENOENT,
        "reused fd must not delete the old watch",
    );
    interest.u64 = DATA_TOKEN + 1;
    syscalls::epoll_ctl(epfd, EPOLL_CTL_ADD, &target, Some(&mut interest)).unwrap();
    let mut ready = [EpollEvent { events: 0, u64: 0 }; 2];
    let mut check_both = || {
        assert_eq!(syscalls::epoll_wait(epfd, &mut ready, 0).unwrap(), 2);
        let mut tokens = [ready[0].u64, ready[1].u64];
        tokens.sort_unstable();
        assert_eq!(tokens, [DATA_TOKEN, DATA_TOKEN + 1]);
    };
    check_both();
    drop(original);
    check_both();

    assert_eq!(syscalls::write_u64(&wake, 1).unwrap(), 8);
    let limit = Instant::now() + Duration::from_secs(5);
    while worker.state() != ThreadState::Exited {
        assert!(
            Instant::now() < limit,
            "poll did not resume on the control fd"
        );
        std::thread::yield_now();
    }
    assert_eq!(worker.join().unwrap(), 0);
    assert_eq!(syscalls::epoll_wait(epfd, &mut ready, 0).unwrap(), 1);
    assert_eq!({ ready[0].u64 }, DATA_TOKEN + 1);
    drop(target);
    drop(replacement);
    assert_eq!(syscalls::epoll_wait(epfd, &mut ready, 0).unwrap(), 0);
}

fn test_epoll_ctl_on_non_epoll_fd_is_einval() {
    let fd = syscalls::eventfd(0, EFD_NONBLOCK).expect("eventfd failed");
    let mut interest = EpollEvent {
        events: EPOLLIN,
        u64: 0,
    };
    assert_errno(
        syscalls::epoll_ctl(&fd, EPOLL_CTL_ADD, &fd, Some(&mut interest)),
        EINVAL,
        "epoll_ctl using an eventfd as the epoll instance",
    );
}

/// A saturated counter is the boundary case for writability: Linux reports
/// `EPOLLOUT` only while `count < ULLONG_MAX - 1`, i.e. while a 1-unit write
/// can still succeed. The eventfd is level-triggered, so a wrong writable
/// flag would surface immediately from `epoll_wait`.
fn test_full_counter_writability_via_epoll() {
    let epfd = syscalls::epoll_create1(0).expect("epoll_create1(0) failed");
    let fd = syscalls::eventfd(0, EFD_NONBLOCK).expect("eventfd failed");
    // Fill the counter to its maximum: UINT64_MAX - 1 is the largest single
    // accepted write, and any further write must now block / EAGAIN.
    assert_eq!(
        syscalls::write_u64(&fd, u64::MAX - 1).unwrap(),
        8,
        "fill write of UINT64_MAX - 1 must succeed"
    );

    let mut interest = EpollEvent {
        events: EPOLLOUT,
        u64: 0,
    };
    syscalls::epoll_ctl(&epfd, EPOLL_CTL_ADD, &fd, Some(&mut interest))
        .expect("epoll_ctl ADD EPOLLOUT failed");

    let mut ready = [EpollEvent { events: 0, u64: 0 }; 4];
    assert_eq!(
        syscalls::epoll_wait(&epfd, &mut ready, 0).unwrap(),
        0,
        "a saturated eventfd must not be reported writable"
    );

    // Draining the counter must make it writable again.
    assert_eq!(
        syscalls::read_u64(&fd).unwrap(),
        u64::MAX - 1,
        "saturated counter must read back"
    );
    let n = syscalls::epoll_wait(&epfd, &mut ready, 0).expect("epoll_wait failed");
    assert_eq!(n, 1, "a drained eventfd must be reported writable");
    assert_ne!(
        ready[0].events & EPOLLOUT,
        0,
        "reported event must carry EPOLLOUT"
    );
}
