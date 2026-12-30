//! Axtests for the vsock event worker's connection-request dispatch.

use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ax_net_runtime::{
    RecvFlags, RecvOptions, SocketOps, VsockEventWorker,
    vsock::{
        VsockAddr, VsockConnId, VsockEvent, VsockStreamTransport, axtest_connection_pending,
        axtest_listen, axtest_unlisten,
    },
};
use ax_runtime::thread::builder;
use axpoll::{IoEvents, Pollable};

/// Listening port for the synthetic request; below the manager's ephemeral
/// range, so it cannot collide with `allocate_port`.
const TEST_LISTEN_PORT: u32 = 0xa5a5;

fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let start = ax_time::monotonic_time();
    while !ready() {
        if ax_time::monotonic_time().saturating_sub(start) >= timeout {
            return false;
        }
        ax_std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// A connection request for a listening port must be published to the accept
/// queue, and the dispatch must complete while the calling task still runs:
/// `publish` re-acquires the same static manager mutex that serves the
/// request, so a dispatch that keeps the request guard alive cannot finish.
///
/// Determinism: the dispatch runs on its own kernel thread and the case
/// observes completion with a deadline, so the reentrant acquisition fails
/// this case instead of wedging the axtest runner; publication is then read
/// from the manager's accept queue.
#[axtest::axtest]
fn connection_request_publishes_without_reentering_the_manager_lock() {
    axtest_listen(TEST_LISTEN_PORT).unwrap();

    let conn_id = VsockConnId {
        peer_addr: VsockAddr {
            cid: 2,
            port: 60000,
        },
        local_port: TEST_LISTEN_PORT,
    };

    let dispatched = Arc::new(AtomicBool::new(false));
    let worker = builder("vsock-conn-request".into())
        .spawn({
            let dispatched = dispatched.clone();
            move || {
                let credit = Arc::new(AtomicUsize::new(128));
                let payload: alloc::vec::Vec<_> = (0..65553).map(|i| (i % 251) as u8).collect();
                let mut worker =
                    VsockEventWorker::with_device_for_test(credit.clone(), payload.clone());
                worker.handle_event_for_test(VsockEvent::ConnectionRequest(conn_id));
                assert!(axtest_connection_pending(TEST_LISTEN_PORT));
                let stream = VsockStreamTransport::accept_for_test(TEST_LISTEN_PORT).unwrap();
                assert!(stream.poll().contains(IoEvents::OUT));

                credit.store(0, Ordering::Release);
                worker.handle_event_for_test(VsockEvent::CreditUpdate(conn_id));
                assert!(!stream.poll().contains(IoEvents::OUT));
                credit.store(64, Ordering::Release);
                worker.handle_event_for_test(VsockEvent::CreditUpdate(conn_id));
                assert!(stream.poll().contains(IoEvents::OUT));

                // One event covers more than a full socket ring. Disconnect
                // while the unread tail is still held by the transport.
                worker.handle_event_for_test(VsockEvent::Received(conn_id, payload.len()));
                worker.handle_event_for_test(VsockEvent::Disconnected(conn_id));
                assert!(stream.poll().contains(IoEvents::IN));
                assert!(!stream.poll().intersects(IoEvents::OUT | IoEvents::RDHUP));
                let mut options = RecvOptions::default();
                let mut prefix = [0u8; 9];
                options.flags = RecvFlags::PEEK;
                assert_eq!(stream.try_recv(&mut prefix[..], &mut options).unwrap(), 9);
                assert_eq!(&prefix[..], &payload[..9]);
                options.flags = RecvFlags::empty();
                let mut received = alloc::vec![0u8; payload.len()];
                for range in [0..9, 9..17, 17..payload.len()] {
                    let n = stream
                        .try_recv(&mut received[range.clone()], &mut options)
                        .unwrap();
                    assert_eq!(n, range.len());
                    worker.resume_for_test();
                }
                assert_eq!(received, payload);
                assert!(stream.poll().contains(IoEvents::RDHUP));
                assert_eq!(stream.try_recv(&mut prefix[..], &mut options).unwrap(), 0);
                drop(stream);
                dispatched.store(true, Ordering::Release);
            }
        })
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || dispatched
            .load(Ordering::Acquire)),
        "vsock connection-request dispatch did not complete"
    );
    worker.join().unwrap();

    axtest_unlisten(TEST_LISTEN_PORT);
}
