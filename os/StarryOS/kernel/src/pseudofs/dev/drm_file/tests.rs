//! Shared DRM waits exercised with real Starry threads, signals and epoll.

use alloc::boxed::Box;
use core::{mem, sync::atomic::AtomicUsize, task::Poll};

use ax_std::os::arceos::task::thread::ThreadState;
use starry_signal::{SignalDisposition, SignalInfo, Signo};

use super::*;
use crate::{
    compat::drm::{
        session::{
            anon_file::FileOperations,
            drv::{
                drm_dev_alloc, drm_dev_get, drm_dev_put, drm_dev_register, drm_dev_unplug,
                drm_dev_unregister,
            },
            drv_types::DrmDriver,
            file::{OpenFile, drm_poll},
        },
        sync::fence::FenceRef,
    },
    file::{
        close_file_like,
        epoll::{Epoll, EpollEvent, EpollFlags},
    },
    task::{
        PidReservation, PidReservationKind, ROOT_PID_NS, Tgid, Thread, Tid, UserThreadOptions,
        prepare_user_thread,
    },
};

fn init_services() {
    static INIT: ax_lazyinit::OnceLock<()> = ax_lazyinit::OnceLock::new();
    INIT.call_once(|| {
        crate::compat::drm::runtime::init().unwrap();
    });
}

fn spawn_user(
    scope: scope_local::Scope,
    entry: impl FnOnce() + Send + 'static,
) -> (UserTaskRef, PidReservation) {
    let reservation =
        PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader).unwrap();
    let identity = reservation.identity();
    let tid = identity.acquire_role::<Tid>().unwrap();
    let process = crate::task::new_test_process_data(
        identity.clone(),
        identity.acquire_role::<Tgid>().unwrap(),
    );
    crate::mm::copy_from_kernel(&mut process.pin_aspace().unwrap().lock()).unwrap();
    let thread = Thread::new(identity, tid, process, None, Default::default(), scope).unwrap();
    let task = prepare_user_thread(
        entry,
        thread,
        UserThreadOptions::new("drm-wait-test").unwrap(),
    )
    .unwrap()
    .stage()
    .unwrap()
    .activate();
    (task, reservation)
}

fn await_blocked(task: &UserTaskRef, boundary: &str, ready: impl Fn() -> bool) {
    let deadline = ax_runtime::hal::time::monotonic_time_nanos() + 2_000_000_000;
    loop {
        if ready() && task.state() == ThreadState::Blocked {
            return;
        }
        assert!(
            ax_runtime::hal::time::monotonic_time_nanos() < deadline,
            "DRM waiter did not park at {boundary}: state={:?} ready={}",
            task.state(),
            ready()
        );
        crate::task::yield_now();
    }
}

#[axtest::axtest]
fn pending_input_fence_is_interrupted_by_a_real_starry_signal() {
    init_services();
    let fence = FenceRef::software().unwrap();
    let input = fence.clone();
    let phase = Arc::new(AtomicUsize::new(0));
    let progress = phase.clone();
    let (task, reservation) = spawn_user(scope_local::Scope::new(), move || {
        // A fixture may receive PID 1, whose default signal dispositions are
        // protected. A caught signal remains deliverable in either case; this
        // kernel entry never returns to userspace to execute the handler.
        unsafe extern "C" fn handler(_: i32) {}
        let current = crate::task::current_user_task();
        current
            .as_thread()
            .signal()
            .process()
            .actions()
            .lock_irqsave()[Signo::SIGUSR1]
            .disposition = SignalDisposition::Handler(handler);
        let fence = input.as_ptr();
        progress.store(1, Ordering::Release);
        assert!(
            crate::compat::drm::runtime::worker::can_block_current(),
            "input fence requires a sleepable user task"
        );
        // SAFETY: The parent retains this software fence through join. Both
        // waits run in a real sleepable Starry user-thread context.
        unsafe {
            assert_eq!(
                crate::compat::drm::sync::dma_fence::dma_fence_wait(fence, true),
                -crate::compat::drm::runtime::config::ERESTARTSYS
            );
            assert_eq!(
                crate::compat::drm::sync::dma_fence::dma_fence_wait_timeout(fence, true, 100),
                -(crate::compat::drm::runtime::config::ERESTARTSYS as c_long)
            );
            assert!(!crate::compat::drm::sync::dma_fence::dma_fence_is_signaled(
                fence
            ));
            progress.store(2, Ordering::Release);
            let infinite = crate::compat::drm::runtime::config::MAX_SCHEDULE_TIMEOUT as c_long;
            assert_eq!(
                crate::compat::drm::sync::dma_fence::dma_fence_wait_timeout(fence, false, infinite),
                infinite
            );
        }
        progress.store(3, Ordering::Release);
    });
    await_blocked(&task, "interruptible input fence", || {
        phase.load(Ordering::Acquire) == 1
    });
    crate::task::send_signal_to_task(&task, None, Some(SignalInfo::new_kernel(Signo::SIGUSR1)))
        .unwrap();
    // The same pending signal cannot complete the uninterruptible wait.
    await_blocked(&task, "uninterruptible input fence", || {
        phase.load(Ordering::Acquire) == 2
    });
    // Consume whole jiffies while the native waiter is parked. An infinite
    // budget must remain the sentinel, not become a very large finite wait
    // when dma_resv passes it on to the next fence.
    let earliest_signal = ax_runtime::hal::time::monotonic_time_nanos()
        + 2_000_000_000 / crate::compat::drm::runtime::config::CONFIG_HZ as u64;
    while ax_runtime::hal::time::monotonic_time_nanos() < earliest_signal {
        crate::task::yield_now();
    }
    // SAFETY: The parent still owns the fence, and signaling wakes native waits.
    unsafe { crate::compat::drm::sync::dma_fence::dma_fence_signal(fence.as_ptr()) };
    assert_eq!(task.join(), 0);
    assert_eq!(phase.load(Ordering::Acquire), 3);
    drop(reservation);
}

unsafe fn drm_events(file: &AnonymousFile) -> &crate::compat::drm::runtime::events::EventSource {
    // SAFETY: The test file owns the session until release_drm.
    unsafe { (*file._private_data.cast::<OpenFile>()).events() }
}

unsafe fn poll_drm(file: *mut AnonymousFile) -> u32 {
    // SAFETY: The test file owns the session until release_drm.
    unsafe { drm_poll((*(*file)._private_data.cast::<OpenFile>()).as_ptr()) }
}

unsafe extern "C" fn release_drm(file: *mut AnonymousFile) -> c_int {
    // SAFETY: Final release takes back the uniquely owned session.
    unsafe { drop(Box::from_raw((*file)._private_data.cast::<OpenFile>())) };
    0
}

#[axtest::axtest]
fn unplug_wakes_an_already_sleeping_epoll_error_only_observer() {
    init_services();
    {
        let device = Arc::new(AtomicUsize::new(0));
        let published = device.clone();
        let result = Arc::new(AtomicU32::new(0));
        let observed = result.clone();
        let mut scope = scope_local::Scope::new();
        *crate::file::FD_TABLE.scope_mut(&mut scope) =
            Some(crate::file::FileTableScope::try_new().unwrap());
        let (task, reservation) = spawn_user(scope, move || {
            // SAFETY: Zeroed driver storage has only nullable pointers and
            // scalar fields. It stays pinned until after device destruction.
            let mut driver = Box::new(unsafe { mem::zeroed::<DrmDriver>() });
            driver.name = c"drm-unplug-test".as_ptr().cast_mut().cast();
            static OPS: FileOperations = FileOperations {
                poll: Some(crate::compat::drm::session::anon_file::PollOps {
                    events: drm_events,
                    readiness: poll_drm,
                }),
                release: Some(release_drm),
                ..FileOperations::new("anon_inode:drm-test")
            };
            // SAFETY: The driver and fops remain live through all fd owners.
            unsafe {
                let dev = drm_dev_alloc(&*driver, ptr::null_mut());
                assert!(!dev.is_null());
                assert_eq!(drm_dev_register(dev, 0), 0);
                let core = Box::into_raw(Box::new(
                    OpenFile::open((*(*dev).primary).index as u32).unwrap(),
                ));
                let raw = crate::compat::drm::session::anon_file::new_file(&OPS, core.cast(), 0);
                assert!(!raw.is_null() && !crate::compat::drm::runtime::config::is_err(raw));
                let slot = reserve_fd(0).unwrap();
                let fd = slot.fd();
                slot.install(raw);
                let epoll = Epoll::new();
                epoll
                    .add(
                        fd,
                        EpollEvent {
                            events: IoEvents::empty(),
                            user_data: 7,
                        },
                        EpollFlags::empty(),
                    )
                    .unwrap();
                published.store(dev as usize, Ordering::Release);
                let events = crate::task::future::block_on(crate::task::future::poll_shared(
                    || {
                        let mut mask = 0;
                        match epoll.poll_events_with(1, |_, event| {
                            mask = event.events;
                            Ok(())
                        }) {
                            Ok(_) => Poll::Ready(mask),
                            Err(StarryError::WouldBlock) => Poll::Pending,
                            Err(error) => panic!("DRM epoll query failed: {error:?}"),
                        }
                    },
                    |sink| epoll.register_shared(sink, IoEvents::IN),
                ));
                observed.store(events, Ordering::Release);
                epoll.delete(fd).unwrap();
                close_file_like(fd).unwrap();
                drm_dev_unregister(dev);
                drm_dev_put(dev);
            }
            crate::file::close_all_fds();
        });
        await_blocked(&task, "epoll terminal observer", || {
            device.load(Ordering::Acquire) != 0
        });
        // SAFETY: The blocked worker owns the registered device. Take another
        // reference so it cannot disappear while this unplug call returns.
        unsafe {
            let dev = device.load(Ordering::Acquire)
                as *mut crate::compat::drm::session::device_types::DrmDevice;
            drm_dev_get(dev);
            drm_dev_unplug(dev);
            drm_dev_put(dev);
        }
        assert_eq!(task.join(), 0);
        assert_eq!(
            result.load(Ordering::Acquire),
            linux_raw_sys::general::EPOLLERR | linux_raw_sys::general::EPOLLHUP
        );
        drop(reservation);
    }
}
