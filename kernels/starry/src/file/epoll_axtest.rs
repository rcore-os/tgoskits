//! Exercise graph serialization with the kernel's actual sleeping mutex.

use alloc::sync::Arc;

use ax_std::os::arceos::task::thread::ThreadState;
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
    let results = Arc::new(RawSpinLock::new([None, None]));
    let graph = lock_epoll_topology();
    let spawn = |index: usize, parent: Arc<Epoll>, child: Arc<dyn FileLike>| {
        let results = results.clone();
        kernel_thread_builder("epoll-reverse-add".into()).spawn(move || {
            let event = EpollEvent {
                events: IoEvents::IN,
                user_data: 0,
            };
            let result = parent.add_file(1, &child, event, EpollFlags::empty());
            results.lock_irqsave()[index] = Some(result);
        })
    };
    // Retain both endpoints until both operations have completed. Otherwise
    // closing the first child could legitimately permit the reverse edge.
    let first = spawn(0, left.clone(), right.clone()).unwrap();
    let second = spawn(1, right.clone(), left.clone());
    let deadline = ax_time::monotonic_time_nanos() + 2_000_000_000;
    let contended = second.as_ref().is_ok_and(|second| {
        while ax_time::monotonic_time_nanos() < deadline {
            if first.state() == ThreadState::Blocked && second.state() == ThreadState::Blocked {
                return true;
            }
            crate::task::yield_now();
        }
        false
    });
    drop(graph);
    let first_result = first.join();
    second.unwrap().join().unwrap();
    first_result.unwrap();
    assert!(contended, "both graph writers must reach the transaction");
    assert!(matches!(
        results.lock_irqsave().as_slice(),
        [Some(Ok(())), Some(Err(StarryError::FilesystemLoop))]
            | [Some(Err(StarryError::FilesystemLoop)), Some(Ok(()))]
    ));
}
