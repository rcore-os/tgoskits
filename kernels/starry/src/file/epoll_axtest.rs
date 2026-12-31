//! Exercise graph serialization with the kernel's actual sleeping mutex.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use ax_std::os::arceos::task::thread::{ThreadHandle, ThreadState};
use axpoll::IoEvents;

use super::{
    FileLike,
    epoll::{Epoll, EpollEvent, EpollFlags},
    epoll_topology::lock_epoll_topology,
};
use crate::{StarryError, sync::RawSpinLock, task::kernel_thread_builder};

#[axtest::axtest]
fn concurrent_reverse_add_is_serialized() {
    let left = Arc::new(Epoll::new());
    let right = Arc::new(Epoll::new());
    let entered = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
    let results = Arc::new(RawSpinLock::new([None, None]));
    let graph = lock_epoll_topology();
    let spawn = |index: usize, parent: Arc<Epoll>, child: Arc<dyn FileLike>| {
        let entered = entered.clone();
        let results = results.clone();
        kernel_thread_builder("epoll-reverse-add".into()).spawn(move || {
            let event = EpollEvent {
                events: IoEvents::IN,
                user_data: 0,
            };
            entered[index].store(true, Ordering::Release);
            let result = parent.add_file(1, &child, event, EpollFlags::empty());
            results.lock_irqsave()[index] = Some(result);
        })
    };
    // Retain both endpoints until both operations have completed. Otherwise
    // closing the first child could legitimately permit the reverse edge.
    let first = spawn(0, left.clone(), right.clone()).unwrap();
    let second = spawn(1, right.clone(), left.clone());
    let contended = Arc::new(AtomicBool::new(false));
    let deadline = ax_time::monotonic_time_nanos() + 2_000_000_000;
    let observer = match second.as_ref() {
        Ok(second) => {
            let first = first.clone();
            let second = second.clone();
            let entered = entered.clone();
            let contended = contended.clone();
            Some(
                kernel_thread_builder("epoll-reverse-add-observer".into()).spawn(move || {
                    if wait_for_blocked_writers(&first, &second, &entered, deadline) {
                        contended.store(true, Ordering::Release);
                    }
                }),
            )
        }
        Err(_) => None,
    };
    // Park the lock owner in `join` so PI adaptive spinning stops seeing the
    // owner on CPU and both waiters can actually block on the graph mutex.
    let observer_result = observer.map(|result| result.map(|handle| handle.join()));
    drop(graph);
    let first_result = first.join();
    let second_result = second.map(|handle| handle.join());
    second_result.unwrap().unwrap();
    first_result.unwrap();
    observer_result
        .expect("observer must start when both writers start")
        .unwrap()
        .unwrap();
    assert!(
        contended.load(Ordering::Acquire),
        "both graph writers must reach the transaction"
    );
    assert!(matches!(
        results.lock_irqsave().as_slice(),
        [Some(Ok(())), Some(Err(StarryError::FilesystemLoop))]
            | [Some(Err(StarryError::FilesystemLoop)), Some(Ok(()))]
    ));
}

fn wait_for_blocked_writers(
    first: &ThreadHandle,
    second: &ThreadHandle,
    entered: &[AtomicBool; 2],
    deadline: u64,
) -> bool {
    while ax_time::monotonic_time_nanos() < deadline {
        if entered[0].load(Ordering::Acquire)
            && entered[1].load(Ordering::Acquire)
            && first.state() == ThreadState::Blocked
            && second.state() == ThreadState::Blocked
        {
            return true;
        }
        crate::task::yield_now();
    }
    false
}
