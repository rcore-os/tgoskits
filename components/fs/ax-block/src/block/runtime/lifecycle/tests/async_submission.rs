use alloc::{
    sync::{Arc, Weak},
    task::Wake,
};
use core::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
    time::Duration,
};
use std::sync::mpsc;

use rdif_block::{
    BlkError, BlockController, ControllerEvent, ControllerState, ControllerUpdate, DriverGeneric,
    OwnedRequest, RequestFlags, RequestOp,
};

use super::{flush_barrier::barrier_test_inner, *};

fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    future.poll(&mut context)
}

fn poll_with_waker<F: Future>(future: Pin<&mut F>, waker: &Waker) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(waker))
}

#[derive(Default)]
struct WakeCounter(AtomicUsize);

impl WakeCounter {
    fn count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

struct ReleaseOnDrop(Option<mpsc::Sender<()>>);

impl ReleaseOnDrop {
    fn release(&mut self) {
        if let Some(release) = self.0.take() {
            release.send(()).expect("the blocked worker remains alive");
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.send(());
        }
    }
}

struct LifecycleLockCheckingWake {
    device: Weak<DeviceInner>,
    wakes: AtomicUsize,
    lock_failures: AtomicUsize,
}

impl LifecycleLockCheckingWake {
    fn observe(&self) {
        let unlocked = self
            .device
            .upgrade()
            .is_some_and(|device| device.lifecycle_gate.try_lock_irqsave().is_some());
        if !unlocked {
            self.lock_failures.fetch_add(1, Ordering::AcqRel);
        }
        self.wakes.fetch_add(1, Ordering::AcqRel);
    }
}

impl Wake for LifecycleLockCheckingWake {
    fn wake(self: Arc<Self>) {
        self.observe();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.observe();
    }
}

struct ChannelLockCheckingWake {
    channel: Weak<BoundedChannel<Submission>>,
    wakes: AtomicUsize,
    lock_failures: AtomicUsize,
}

impl ChannelLockCheckingWake {
    fn observe(&self) {
        let unlocked = self
            .channel
            .upgrade()
            .is_some_and(|channel| channel.state_is_unlocked());
        if !unlocked {
            self.lock_failures.fetch_add(1, Ordering::AcqRel);
        }
        self.wakes.fetch_add(1, Ordering::AcqRel);
    }
}

impl Wake for ChannelLockCheckingWake {
    fn wake(self: Arc<Self>) {
        self.observe();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.observe();
    }
}

struct AsyncSubmissionController {
    queue: Option<LifecycleQueue>,
}

impl DriverGeneric for AsyncSubmissionController {
    fn name(&self) -> &str {
        "async-submission-controller"
    }
}

impl BlockController for AsyncSubmissionController {
    fn device_info(&self) -> DeviceInfo {
        test_queue_info().device
    }

    fn max_io_queues(&self) -> usize {
        1
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { .. } => Ok(ControllerUpdate::with_resources(
                ControllerState::Ready,
                vec![Box::new(
                    self.queue.take().expect("async test queue is single-use"),
                )],
                Vec::new(),
            )),
            ControllerEvent::Shutdown | ControllerEvent::Watchdog { .. } => {
                Ok(ControllerUpdate::state(ControllerState::Shutdown))
            }
            _ => Ok(ControllerUpdate::state(ControllerState::Ready)),
        }
    }
}

fn async_submission_handle() -> Arc<DeviceRef> {
    DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "async-submission-test",
        Vec::<BlockIrqSource>::new(),
        Box::new(AsyncSubmissionController {
            queue: Some(LifecycleQueue {
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
        }),
    ))
    .expect("async submission test controller starts")
}

fn flush_request(flags: RequestFlags) -> OwnedRequest {
    OwnedRequest {
        op: RequestOp::Flush,
        lba: 0,
        block_count: 0,
        data: None,
        flags,
    }
}

fn read_request(lba: u64, info: QueueInfo) -> OwnedRequest {
    OwnedRequest {
        op: RequestOp::Read,
        lba,
        block_count: 1,
        data: Some(crate::block::runtime::dma::prepare_read(test_dma(), info.limits, 512).unwrap()),
        flags: RequestFlags::NONE,
    }
}

fn submission(request: OwnedRequest) -> Submission {
    let (_group, mut senders) = CompletionGroup::pairs(1).unwrap();
    Submission {
        request,
        completion: senders
            .pop_front()
            .expect("single test submission has one sender"),
    }
}

fn fill_channel_with_flush(channel: &BoundedChannel<Submission>) {
    assert!(matches!(
        channel.try_enqueue_no_notify(submission(flush_request(RequestFlags::NONE))),
        Ok(0)
    ));
}

#[test]
fn async_submit_returns_owned_request_when_no_cpu_channel_is_available() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let cpu_channels = core::mem::take(&mut *handle.inner.cpu_channels.lock_irqsave());
    assert!(!cpu_channels.is_empty());

    let request = flush_request(RequestFlags::NONE);
    let mut future = Box::pin(handle.submit_owned_async(request));
    match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => {
            assert_eq!(error.error, BlkError::Io);
            assert_eq!(error.into_request().op, RequestOp::Flush);
        }
        Poll::Ready(Ok(_)) => panic!("a device without a CPU channel accepted a request"),
        Poll::Pending => panic!("missing CPU channel must fail without waiting"),
    }

    drop(future);
    *handle.inner.cpu_channels.lock_irqsave() = cpu_channels;
    assert_eq!(handle.shutdown(), 0);
}

#[test]
fn data_admission_waits_on_flush_and_rolls_back_when_cancelled() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().flush_active = true;

    let mut future = Box::pin(inner.acquire_data_async(RequestOp::Read, 1, false));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 0);

    drop(future);
    let gate = inner.lifecycle_gate.lock_irqsave();
    assert_eq!(gate.active_data, 0);
    assert!(gate.flush_active);
}

#[test]
fn flush_admission_holds_and_rolls_back_while_draining_data() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().active_data = 1;

    let mut future = Box::pin(inner.acquire_flush_async(false));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert!(inner.lifecycle_gate.lock_irqsave().flush_active);

    drop(future);
    let gate = inner.lifecycle_gate.lock_irqsave();
    assert_eq!(gate.active_data, 1);
    assert!(!gate.flush_active);
}

#[test]
fn flush_drain_notification_between_check_and_wait_is_observed() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().active_data = 1;
    let publisher = Arc::clone(&inner);
    inner.set_admission_wait_hook(move || {
        publisher.request_completed(RequestOp::Read);
    });

    let mut future = core::pin::pin!(inner.acquire_flush_async(false));
    let permit = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        Poll::Pending => panic!("data-drain notification was lost before awaiting the listener"),
        Poll::Ready(Err(error)) => panic!("flush admission failed unexpectedly: {error:?}"),
    };
    let gate = inner.lifecycle_gate.lock_irqsave();
    assert_eq!(gate.active_data, 0);
    assert!(gate.flush_active);
    drop(gate);
    drop(permit);
}

#[test]
fn second_flush_cancel_and_nowait_preserve_gate_owner() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    let mut owner_future = Box::pin(inner.acquire_flush_async(false));
    let owner = match poll_once(owner_future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("the first flush should own an idle gate"),
    };
    drop(owner_future);

    let mut waiting = Box::pin(inner.acquire_flush_async(false));
    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    drop(waiting);
    assert!(inner.lifecycle_gate.lock_irqsave().flush_active);

    let mut nowait = Box::pin(inner.acquire_flush_async(true));
    assert!(matches!(
        poll_once(nowait.as_mut()),
        Poll::Ready(Err(BlkError::Retry))
    ));
    drop(nowait);
    assert!(inner.lifecycle_gate.lock_irqsave().flush_active);

    drop(owner);
    assert!(!inner.lifecycle_gate.lock_irqsave().flush_active);
}

#[test]
fn nowait_and_cancelled_mutation_admission_preserve_gate_count() {
    for op in [RequestOp::Write, RequestOp::WriteZeroes] {
        crate::os::task::install_test_runtime_ops();
        let inner = barrier_test_inner();
        inner.lifecycle_gate.lock_irqsave().flush_active = true;

        let mut future = Box::pin(inner.acquire_data_async(op, 1, true));
        assert!(matches!(
            poll_once(future.as_mut()),
            Poll::Ready(Err(BlkError::Retry))
        ));
        assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 0);
        drop(future);
        inner.lifecycle_gate.lock_irqsave().flush_active = false;
        let mut admitted = core::pin::pin!(inner.acquire_data_async(op, 1, false));
        let Poll::Ready(Ok(permit)) = poll_once(admitted.as_mut()) else {
            panic!("unblocked mutation must acquire admission");
        };
        assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 1);
        drop(permit);
        assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 0);
    }
}

#[test]
fn ordinary_admission_future_remains_pending_in_nonblocking_context() {
    crate::os::task::install_test_runtime_ops();
    let _can_block = crate::os::task::test_can_block(false);
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().flush_active = true;

    let mut future = Box::pin(inner.acquire_data_async(RequestOp::Read, 1, false));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 0);

    drop(future);
    assert!(inner.lifecycle_gate.lock_irqsave().flush_active);
}

#[test]
fn admission_state_published_before_first_listener_check_is_observed() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();

    let mut future = Box::pin(inner.acquire_data_async(RequestOp::Read, 1, false));
    let permit = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        Poll::Pending => panic!("admission should be available immediately"),
        Poll::Ready(Err(_)) => panic!("admission should succeed immediately"),
    };
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 1);
    drop(permit);
    drop(future);
}

#[test]
fn admission_notification_after_pending_poll_rechecks_the_gate() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().flush_active = true;

    let mut future = Box::pin(inner.acquire_data_async(RequestOp::Read, 1, false));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));

    inner.lifecycle_gate.lock_irqsave().flush_active = false;
    inner.admission_async_waiters.notify_all();
    let permit = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        Poll::Pending => panic!("notified admission remained pending"),
        Poll::Ready(Err(_)) => panic!("notified admission returned an error"),
    };
    drop(permit);
    drop(future);
}

#[test]
fn permit_release_wakes_sync_and_async_admission_waiters() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    let mut owner_future = Box::pin(inner.acquire_flush_async(false));
    let owner = match poll_once(owner_future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("the flush should own an idle gate"),
    };
    drop(owner_future);

    let counter = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&counter));
    let mut async_waiter = core::pin::pin!(inner.acquire_data_async(RequestOp::Read, 1, false));
    assert!(matches!(
        poll_with_waker(async_waiter.as_mut(), &waker),
        Poll::Pending
    ));

    let (registered_tx, registered_rx) = mpsc::channel();
    inner
        .data_gate_waiters
        .set_registration_hook(move || registered_tx.send(()).unwrap());
    let sync_device = Arc::clone(&inner);
    let (result_tx, result_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let sync_waiter = std::thread::spawn(move || {
        let result = sync_device.enter_data_submissions(1, SubmissionAdmission::Blocking);
        let admitted = result.is_ok();
        result_tx.send(result).unwrap();
        release_rx.recv().unwrap();
        if admitted {
            sync_device.release_submission_admission(RequestOp::Read, 1);
        }
    });
    registered_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("synchronous admission waiter did not register");

    drop(owner);
    assert_eq!(counter.count(), 1);
    assert_eq!(
        result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("synchronous admission waiter was not woken"),
        Ok(())
    );
    let async_permit = match poll_with_waker(async_waiter.as_mut(), &waker) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("asynchronous admission waiter was not woken"),
    };
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 2);

    release_tx.send(()).unwrap();
    sync_waiter.join().unwrap();
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 1);
    drop(async_permit);
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 0);
}

#[test]
fn admission_publisher_invokes_waker_after_releasing_gate_lock() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    let mut owner_future = Box::pin(inner.acquire_flush_async(false));
    let owner = match poll_once(owner_future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("the flush should own an idle gate"),
    };
    drop(owner_future);

    let wake = Arc::new(LifecycleLockCheckingWake {
        device: Arc::downgrade(&inner),
        wakes: AtomicUsize::new(0),
        lock_failures: AtomicUsize::new(0),
    });
    let waker = Waker::from(Arc::clone(&wake));
    let mut future = core::pin::pin!(inner.acquire_data_async(RequestOp::Read, 1, false));
    assert!(matches!(
        poll_with_waker(future.as_mut(), &waker),
        Poll::Pending
    ));

    drop(owner);
    assert_eq!(wake.wakes.load(Ordering::Acquire), 1);
    assert_eq!(wake.lock_failures.load(Ordering::Acquire), 0);
    let permit = match poll_with_waker(future.as_mut(), &waker) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("admission future did not observe the published gate state"),
    };
    drop(permit);
}

#[test]
fn admission_notification_between_check_and_wait_is_observed() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().flush_active = true;
    let publisher = Arc::clone(&inner);
    inner.set_admission_wait_hook(move || {
        publisher.release_submission_admission(RequestOp::Flush, 1);
    });

    let mut future = core::pin::pin!(inner.acquire_data_async(RequestOp::Read, 1, false));
    let permit = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        Poll::Pending => panic!("admission notification was lost before awaiting the listener"),
        Poll::Ready(Err(error)) => panic!("admission failed unexpectedly: {error:?}"),
    };
    let gate = inner.lifecycle_gate.lock_irqsave();
    assert!(!gate.flush_active);
    assert_eq!(gate.active_data, 1);
    drop(gate);
    drop(permit);
}

#[test]
fn flush_gate_notification_between_check_and_wait_is_observed() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    let mut owner_future = Box::pin(inner.acquire_flush_async(false));
    let owner = match poll_once(owner_future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("the first flush should own an idle gate"),
    };
    drop(owner_future);
    inner.set_admission_wait_hook(move || drop(owner));

    let mut future = core::pin::pin!(inner.acquire_flush_async(false));
    let permit = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        Poll::Pending => panic!("flush gate notification was lost before awaiting the listener"),
        Poll::Ready(Err(error)) => panic!("flush admission failed unexpectedly: {error:?}"),
    };
    assert!(inner.lifecycle_gate.lock_irqsave().flush_active);
    drop(permit);
}

#[test]
fn channel_async_waiter_is_woken_after_capacity_is_released() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let channel = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&channel);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&channel),
    };
    let release = Arc::clone(&channel);
    channel.set_space_wait_hook(move || {
        drop(
            release
                .try_recv()
                .expect("the test placeholder still occupies the channel"),
        );
    });

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    let subscription = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(subscription)) => subscription,
        Poll::Pending => panic!("capacity notification was lost before awaiting the listener"),
        Poll::Ready(Err(error)) => panic!("async submission failed: {:?}", error.error),
    };
    assert_eq!(channel.queued_len(), 1);
    drop(subscription);
    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn channel_capacity_publisher_invokes_waker_after_releasing_state_lock() {
    crate::os::task::install_test_runtime_ops();
    let notification = runtime_ops().unwrap().notification();
    let channel = Arc::new(BoundedChannel::with_item_notification(1, notification).unwrap());
    fill_channel_with_flush(&channel);

    let wake = Arc::new(ChannelLockCheckingWake {
        channel: Arc::downgrade(&channel),
        wakes: AtomicUsize::new(0),
        lock_failures: AtomicUsize::new(0),
    });
    let waker = Waker::from(Arc::clone(&wake));
    let mut listener = core::pin::pin!(channel.listen_for_space());
    assert!(matches!(
        poll_with_waker(listener.as_mut(), &waker),
        Poll::Pending
    ));

    drop(
        channel
            .try_recv()
            .expect("the test placeholder still occupies the channel"),
    );
    assert_eq!(wake.wakes.load(Ordering::Acquire), 1);
    assert_eq!(wake.lock_failures.load(Ordering::Acquire), 0);
    assert!(matches!(
        poll_with_waker(listener.as_mut(), &waker),
        Poll::Ready(())
    ));
}

#[test]
fn released_capacity_wakes_sync_and_async_channel_waiters() {
    crate::os::task::install_test_runtime_ops();
    let notification = runtime_ops().unwrap().notification();
    let channel = Arc::new(BoundedChannel::with_item_notification(1, notification).unwrap());
    fill_channel_with_flush(&channel);

    let counter = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&counter));
    let mut listener = core::pin::pin!(channel.listen_for_space());
    assert!(matches!(
        poll_with_waker(listener.as_mut(), &waker),
        Poll::Pending
    ));

    let (registered_tx, registered_rx) = mpsc::channel();
    channel.set_capacity_registration_hook(move || registered_tx.send(()).unwrap());
    let sender_channel = Arc::clone(&channel);
    let (sent_tx, sent_rx) = mpsc::channel();
    let sender = std::thread::spawn(move || {
        let sent = sender_channel
            .send(submission(flush_request(RequestFlags::NONE)), false)
            .is_ok();
        sent_tx.send(sent).unwrap();
    });
    registered_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("synchronous capacity waiter did not register");

    drop(
        channel
            .try_recv()
            .expect("the test placeholder still occupies the channel"),
    );
    assert_eq!(counter.count(), 1);
    assert!(matches!(
        poll_with_waker(listener.as_mut(), &waker),
        Poll::Ready(())
    ));
    assert!(
        sent_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("synchronous capacity waiter was not woken")
    );
    sender.join().unwrap();
    assert_eq!(channel.queued_len(), 1);
    drop(channel.try_recv());
}

#[test]
fn async_submit_repoll_replaces_channel_capacity_waker() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let first = Arc::new(WakeCounter::default());
    let first_waker = Waker::from(Arc::clone(&first));
    let second = Arc::new(WakeCounter::default());
    let second_waker = Waker::from(Arc::clone(&second));
    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(
        poll_with_waker(future.as_mut(), &first_waker),
        Poll::Pending
    ));
    assert!(matches!(
        poll_with_waker(future.as_mut(), &second_waker),
        Poll::Pending
    ));

    drop(
        replacement
            .try_recv()
            .expect("the test placeholder still occupies the channel"),
    );
    assert_eq!(first.count(), 0);
    assert_eq!(second.count(), 1);
    let subscription = match poll_with_waker(future.as_mut(), &second_waker) {
        Poll::Ready(Ok(subscription)) => subscription,
        Poll::Ready(Err(error)) => panic!("async submission failed: {:?}", error.error),
        Poll::Pending => panic!("notified submit future remained pending"),
    };
    drop(subscription);
    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn ordinary_channel_wait_remains_pending_in_nonblocking_context() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let channel = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&channel);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&channel),
    };

    let can_block = crate::os::task::test_can_block(false);
    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert!(handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(channel.queued_len(), 1);
    drop(future);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    drop(can_block);
    let _ = handle.shutdown();
}

#[test]
fn channel_close_wakes_every_async_capacity_waiter() {
    crate::os::task::install_test_runtime_ops();
    let notification = runtime_ops().unwrap().notification();
    let channel = BoundedChannel::with_item_notification(1, notification).unwrap();
    assert!(matches!(channel.try_enqueue_no_notify(1), Ok(0)));

    let mut first = core::pin::pin!(channel.listen_for_space());
    let mut second = core::pin::pin!(channel.listen_for_space());
    assert!(matches!(poll_once(first.as_mut()), Poll::Pending));
    assert!(matches!(poll_once(second.as_mut()), Poll::Pending));

    channel.close();
    assert!(matches!(poll_once(first.as_mut()), Poll::Ready(())));
    assert!(matches!(poll_once(second.as_mut()), Poll::Ready(())));
}

#[test]
fn async_flush_nowait_rolls_back_gate_after_data_drain_rejection() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().active_data = 1;

    let mut future = core::pin::pin!(inner.acquire_flush_async(true));
    assert!(matches!(
        poll_once(future.as_mut()),
        Poll::Ready(Err(BlkError::Retry))
    ));
    let gate = inner.lifecycle_gate.lock_irqsave();
    assert_eq!(gate.active_data, 1);
    assert!(!gate.flush_active);
}

#[test]
fn async_admission_returns_io_after_teardown_begins() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().phase = DevicePhase::Stopping;

    let mut future = core::pin::pin!(inner.acquire_data_async(RequestOp::Read, 1, false));
    assert!(matches!(
        poll_once(future.as_mut()),
        Poll::Ready(Err(BlkError::Io))
    ));
}

#[test]
fn async_data_submit_waiting_on_flush_gate_returns_dma_when_device_fails() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let mut owner_future = Box::pin(handle.inner.acquire_flush_async(false));
    let owner = match poll_once(owner_future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("the flush should own an idle gate"),
    };
    drop(owner_future);

    let wake = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&wake));
    let mut future = Box::pin(handle.submit_owned_async(read_request(0, test_queue_info())));
    assert!(matches!(
        poll_with_waker(future.as_mut(), &waker),
        Poll::Pending
    ));
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 0);

    handle.inner.mark_failed();
    assert_eq!(wake.count(), 1);
    let error = match poll_with_waker(future.as_mut(), &waker) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("a failed device admitted the pending data submission"),
        Poll::Pending => panic!("device failure did not wake the data admission waiter"),
    };
    assert_eq!(error.error, BlkError::Io);
    let returned = error.into_request();
    assert_eq!(returned.op, RequestOp::Read);
    assert!(returned.data.is_some());
    drop(crate::block::runtime::dma::complete_without_submit(
        returned.data,
    ));
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 0);

    drop(future);
    drop(owner);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    let _ = handle.shutdown();
}

#[test]
fn async_flush_submit_waiting_on_data_drain_rolls_back_when_device_fails() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let mut owner_future = Box::pin(handle.inner.acquire_data_async(RequestOp::Read, 1, false));
    let owner = match poll_once(owner_future.as_mut()) {
        Poll::Ready(Ok(permit)) => permit,
        _ => panic!("the data request should own an idle gate"),
    };
    drop(owner_future);

    let wake = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&wake));
    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(
        poll_with_waker(future.as_mut(), &waker),
        Poll::Pending
    ));
    {
        let gate = handle.inner.lifecycle_gate.lock_irqsave();
        assert_eq!(gate.active_data, 1);
        assert!(gate.flush_active);
    }

    handle.inner.mark_failed();
    assert_eq!(wake.count(), 1);
    let error = match poll_with_waker(future.as_mut(), &waker) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("a failed device admitted the pending flush submission"),
        Poll::Pending => panic!("device failure did not wake the flush drain waiter"),
    };
    assert_eq!(error.error, BlkError::Io);
    assert_eq!(error.into_request().op, RequestOp::Flush);
    {
        let gate = handle.inner.lifecycle_gate.lock_irqsave();
        assert_eq!(gate.active_data, 1);
        assert!(!gate.flush_active);
    }

    drop(future);
    drop(owner);
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 0);
    let _ = handle.shutdown();
}

#[test]
fn async_submit_waits_for_full_channel_and_rolls_back_on_cancel() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert!(handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    drop(future);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(replacement.queued_len(), 1);
    let stats = handle.io_stats();
    assert_eq!(
        stats,
        crate::block::runtime::BlockIoStats {
            busy_ns: stats.busy_ns,
            ..Default::default()
        },
        "a request cancelled or returned before enqueue is not completed I/O"
    );
    let _ = handle.shutdown();
}

#[test]
fn async_data_submit_waits_for_full_channel_and_rolls_back_on_cancel() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(read_request(0, test_queue_info())));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 1);
    assert_eq!(replacement.queued_len(), 1);

    assert_eq!(handle.io_stats().inflight, 1);
    drop(future);
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 0);
    assert_eq!(replacement.queued_len(), 1);
    let stats = handle.io_stats();
    assert_eq!(
        stats,
        crate::block::runtime::BlockIoStats {
            busy_ns: stats.busy_ns,
            ..Default::default()
        },
        "a request cancelled or returned before enqueue is not completed I/O"
    );
    let _ = handle.shutdown();
}

#[test]
fn async_submit_full_channel_returns_retry_when_channel_retires() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    replacement.close();

    let error = match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("a retired channel accepted a submission"),
        Poll::Pending => panic!("channel retirement did not wake the submit future"),
    };
    assert_eq!(error.error, BlkError::Retry);
    assert_eq!(error.into_request().op, RequestOp::Flush);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(replacement.queued_len(), 1);
    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn async_submit_waiting_on_full_channel_returns_io_when_device_fails() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert!(handle.inner.lifecycle_gate.lock_irqsave().flush_active);

    handle.inner.mark_failed();
    let error = match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("a failed device accepted a pending submission"),
        Poll::Pending => panic!("device failure did not wake the pending submit future"),
    };
    assert_eq!(error.error, BlkError::Io);
    assert_eq!(error.into_request().op, RequestOp::Flush);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(replacement.queued_len(), 1);

    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn async_data_submit_waiting_on_full_channel_returns_dma_when_device_fails() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(read_request(0, test_queue_info())));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 1);

    handle.inner.mark_failed();
    let error = match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("a failed device accepted a pending data submission"),
        Poll::Pending => panic!("device failure did not wake the pending data submission"),
    };
    assert_eq!(error.error, BlkError::Io);
    let returned = error.into_request();
    assert_eq!(returned.op, RequestOp::Read);
    assert!(returned.data.is_some());
    drop(crate::block::runtime::dma::complete_without_submit(
        returned.data,
    ));
    assert_eq!(handle.inner.lifecycle_gate.lock_irqsave().active_data, 0);
    assert_eq!(replacement.queued_len(), 1);

    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn async_submit_nowait_returns_request_when_channel_is_full() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&replacement);
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NOWAIT)));
    let error = match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("NOWAIT request entered a full channel"),
        Poll::Pending => panic!("NOWAIT request waited on a full channel"),
    };
    assert_eq!(error.error, BlkError::Retry);
    assert_eq!(error.into_request().op, RequestOp::Flush);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(replacement.queued_len(), 1);
    drop(future);
    let error = match handle.submit_owned(flush_request(RequestFlags::NOWAIT)) {
        Err(error) => error,
        Ok(_) => panic!("synchronous NOWAIT request entered a full channel"),
    };
    assert_eq!(error.error, BlkError::Retry);
    assert_eq!(error.into_request().op, RequestOp::Flush);
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(replacement.queued_len(), 1);
    let stats = handle.io_stats();
    assert_eq!(
        stats,
        crate::block::runtime::BlockIoStats {
            busy_ns: stats.busy_ns,
            ..Default::default()
        },
        "a request cancelled or returned before enqueue is not completed I/O"
    );
    let _ = handle.shutdown();
}

#[test]
fn async_submit_nowait_never_waits_on_channel_owner() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let (owner_ready_tx, owner_ready_rx) = mpsc::channel();
    let (release_owner_tx, release_owner_rx) = mpsc::channel();
    let owner_channel = Arc::clone(&replacement);
    let owner = std::thread::spawn(move || {
        owner_channel.with_state_lock_held(|| {
            owner_ready_tx.send(()).unwrap();
            release_owner_rx.recv().unwrap();
        });
    });
    owner_ready_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("channel owner did not acquire the state lock");

    let contender_handle = Arc::clone(&handle);
    let (poll_started_tx, poll_started_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let contender = std::thread::spawn(move || {
        let mut future = core::pin::pin!(
            contender_handle.submit_owned_async(flush_request(RequestFlags::NOWAIT))
        );
        poll_started_tx.send(()).unwrap();
        let result = match poll_once(future.as_mut()) {
            Poll::Ready(Err(error)) => Ok((error.error, error.into_request().op)),
            Poll::Ready(Ok(subscription)) => {
                drop(subscription);
                Err("NOWAIT request entered a channel owned by another context")
            }
            Poll::Pending => Err("NOWAIT request returned Pending"),
        };
        result_tx.send(result).unwrap();
    });
    poll_started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("NOWAIT contender did not start polling");
    let result = result_rx.recv_timeout(Duration::from_secs(1));

    release_owner_tx
        .send(())
        .expect("channel owner remains blocked on the release signal");
    owner.join().unwrap();
    contender.join().unwrap();

    assert_eq!(
        result.expect("NOWAIT submission blocked on the channel owner"),
        Ok((BlkError::Retry, RequestOp::Flush))
    );
    assert!(!handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    assert_eq!(replacement.queued_len(), 0);
    let _ = handle.shutdown();
}

#[test]
fn dropping_async_completion_receiver_keeps_enqueued_submission() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let replacement = original.hctx.new_submission_channel().unwrap();
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: Arc::clone(&replacement),
    };

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    let subscription = match poll_once(future.as_mut()) {
        Poll::Ready(Ok(subscription)) => subscription,
        Poll::Ready(Err(error)) => panic!("flush submission failed: {:?}", error.error),
        Poll::Pending => panic!("an empty test channel did not accept the flush"),
    };
    assert_eq!(replacement.queued_len(), 1);
    assert!(handle.inner.lifecycle_gate.lock_irqsave().flush_active);
    drop(subscription);
    assert_eq!(replacement.queued_len(), 1);
    assert!(handle.inner.lifecycle_gate.lock_irqsave().flush_active);

    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn async_submit_keeps_sticky_channel_after_mapping_replacement() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    handle.inner.lifecycle_gate.lock_irqsave().flush_active = true;

    let mut future = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(matches!(poll_once(future.as_mut()), Poll::Pending));

    let replacement = original.hctx.add_submission_channel().unwrap();
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: Arc::clone(&original.hctx),
        channel: replacement,
    };
    original.channel.close();
    handle.inner.lifecycle_gate.lock_irqsave().flush_active = false;
    handle.inner.admission_async_waiters.notify_all();

    match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => assert_eq!(error.error, BlkError::Retry),
        Poll::Ready(Ok(_)) => panic!("future re-selected a replacement channel"),
        Poll::Pending => panic!("sticky channel future remained pending after admission wake"),
    }
    drop(future);
    let _ = handle.shutdown();
}

#[test]
fn async_validation_error_returns_prepared_dma_to_the_caller() {
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    let info = test_queue_info();
    let request = read_request(info.device.num_blocks, info);

    let mut future = Box::pin(handle.submit_owned_async(request));
    let error = match poll_once(future.as_mut()) {
        Poll::Ready(Err(error)) => error,
        Poll::Ready(Ok(_)) => panic!("an out-of-range request was accepted"),
        Poll::Pending => panic!("request validation unexpectedly waited"),
    };
    assert_eq!(
        error.error,
        BlkError::InvalidBlockIndex(info.device.num_blocks)
    );
    let returned = error.into_request();
    assert!(returned.data.is_some());
    drop(crate::block::runtime::dma::complete_without_submit(
        returned.data,
    ));
    drop(future);
    assert_eq!(handle.shutdown(), 0);
}

fn passthrough_device(
    reported_info: QueueInfo,
    omit_shutdown_completions: bool,
) -> (
    RdifBlockDevice,
    mpsc::Receiver<BatchingQueueEvent>,
    Weak<BatchingQueueCounters>,
) {
    let (events, receiver) = mpsc::channel();
    let counters = Arc::new(BatchingQueueCounters::default());
    let owner = Arc::downgrade(&counters);
    let queue = BatchingReadQueue {
        counters,
        reported_info,
        next_id: 0,
        pending: Vec::new(),
        fail_next_drain: false,
        probe: Some(BatchingQueueProbe {
            events,
            release_first_submission: None,
            omit_shutdown_completions,
        }),
    };
    let device = RdifBlockDevice::new_with_irqs(
        "passthrough",
        [BlockIrqSource {
            source_id: 0,
            irq: IrqId::new(IrqDomainId(1), HwIrq(18)),
        }],
        Box::new(BatchingReadController { queue: Some(queue) }),
    );
    (device, receiver, owner)
}

#[test]
fn root_handoff_requires_the_bound_disk_regardless_of_display_name() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    configure_test_irq_registrar(Arc::clone(&log));
    let make_disk = |name: &str| {
        RdifBlockDevice::new_with_irqs(
            name,
            [BlockIrqSource {
                source_id: 0,
                irq: IrqId::new(IrqDomainId(1), HwIrq(20)),
            }],
            Box::new(LifecycleController {
                queue: Some(LifecycleQueue {
                    log: Arc::clone(&log),
                }),
                log: Arc::clone(&log),
                repeat_device_info_on_quiesce: false,
            }),
        )
    };
    let original = BlockRuntime::from_rdif_devices([make_disk("nvme0n1")]);
    let renamed = BlockRuntime::from_rdif_devices([make_disk("system disk")]);
    let root = &renamed.devices()[0];
    assert!(original.can_handoff_root(&original.devices()[0], 42));
    assert!(renamed.can_handoff_root(root, 42));
    assert!(!renamed.can_handoff_root(&original.devices()[0], 42));
    assert!(!renamed.can_handoff_root(root, 43));
    let other = || {
        RdifBlockDevice::new_with_irqs(
            "nvme0n1",
            [],
            Box::new(AsyncSubmissionController {
                queue: Some(LifecycleQueue {
                    log: Arc::clone(&log),
                }),
            }),
        )
    };
    let unsupported = BlockRuntime::from_rdif_devices([other()]);
    assert!(!unsupported.can_handoff_root(&unsupported.devices()[0], 42));
    let multiple = BlockRuntime::from_rdif_devices([make_disk("nvme0n1"), other()]);
    assert!(!multiple.can_handoff_root(&multiple.devices()[0], 42));
    renamed.release_irqs_for_passthrough().unwrap();
    assert!(!renamed.can_handoff_root(root, 42));
}

#[test]
fn passthrough_drains_data_and_flushes_before_disabling_irqs() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    for flush in [false, true] {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        configure_test_irq_registrar(Arc::clone(&log));
        let info = test_queue_info();
        let (device, accepted, queue_owner) = passthrough_device(info, false);
        let runtime = BlockRuntime::from_rdif_devices([
            device,
            RdifBlockDevice::new_with_irqs(
                "later-device",
                [],
                Box::new(AsyncSubmissionController {
                    queue: Some(LifecycleQueue {
                        log: Arc::clone(&log),
                    }),
                }),
            ),
        ]);
        let handle = &runtime.devices()[0];
        let later = Arc::clone(&runtime.devices()[1]);
        {
            let _atomic = crate::os::task::test_can_block(false);
            assert!(!runtime.can_drain());
            assert_eq!(
                runtime.release_irqs_for_passthrough(),
                Err(BlockError::WouldBlock)
            );
        }
        assert!(runtime.can_drain());
        let request = if flush {
            flush_request(RequestFlags::NONE)
        } else {
            read_request(0, info)
        };
        let first = handle
            .submit_owned(request)
            .unwrap_or_else(|e| panic!("submit: {:?}", e.error));
        let one = BatchingQueueEvent::Accepted {
            count: 1,
            pending: 1,
        };
        assert_eq!(accepted.recv_timeout(Duration::from_secs(1)).unwrap(), one);
        // With the only hardware slot occupied this read is still in software.
        let queued = (!flush).then(|| {
            handle
                .submit_owned(read_request(1, info))
                .unwrap_or_else(|e| panic!("second submit: {:?}", e.error))
        });
        let during_drain = Arc::clone(&log);
        handle.inner.data_drain_waiters.set_waiting_hook(move || {
            let Err(rejected) = later.submit_owned(flush_request(RequestFlags::NONE)) else {
                panic!("another device still admitted I/O while the first drained");
            };
            assert_eq!(rejected.error, BlkError::Io);
            assert!(!during_drain.lock().unwrap().contains(&"irq_disable_sync"));
            assert_eq!(
                TEST_IRQ_REGISTRAR.run_registered_action(),
                BlockIrqOutcome::Wake
            );
            if !flush {
                assert_eq!(
                    accepted.recv_timeout(Duration::from_secs(1)).unwrap(),
                    BatchingQueueEvent::Drained { count: 1 }
                );
                assert_eq!(accepted.recv_timeout(Duration::from_secs(1)).unwrap(), one);
                assert_eq!(
                    TEST_IRQ_REGISTRAR.run_registered_action(),
                    BlockIrqOutcome::Wake
                );
            }
            // The worker publishes this after notifying the drain waiter. The
            // notification must survive until the registered task actually waits.
            assert_eq!(
                accepted.recv_timeout(Duration::from_secs(1)).unwrap(),
                BatchingQueueEvent::Drained { count: 1 }
            );
        });
        assert_eq!(runtime.release_irqs_for_passthrough(), Ok(1));
        assert!(!runtime.can_drain());
        assert!(queue_owner.upgrade().is_none());
        assert_eq!(runtime.release_irqs_for_passthrough(), Ok(0));
        for subscription in core::iter::once(first).chain(queued) {
            let mut completion = core::pin::pin!(subscription.recv_async());
            let Poll::Ready(completed) = poll_once(completion.as_mut()) else {
                panic!("shutdown returned with an unresolved submission");
            };
            assert_eq!(completed.result, Ok(()));
            assert_eq!(
                completed.data.map(|data| data.len().get()),
                (!flush).then_some(512)
            );
        }
        let events = log.lock().unwrap();
        assert!(log_position(&events, "irq_disable_sync") < log_position(&events, "irq_free"));
    }
}

#[test]
fn passthrough_timeout_keeps_owners_until_a_suspended_sender_cancels() {
    let _clock = crate::os::task::advance_on_timeout();
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    configure_test_irq_registrar(Arc::clone(&log));
    let (device, _events, queue_owner) = passthrough_device(test_queue_info(), false);
    let runtime = BlockRuntime::from_rdif_devices([device]);
    let handle = &runtime.devices()[0];
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let full = original.hctx.new_submission_channel().unwrap();
    fill_channel_with_flush(&full);
    handle.inner.cpu_channels.lock_irqsave()[0].channel = full;
    let mut sender = Box::pin(handle.submit_owned_async(flush_request(RequestFlags::NONE)));
    assert!(poll_once(sender.as_mut()).is_pending());
    // Retrying without retiring the permit must not bypass the drain.
    for _ in 0..2 {
        assert_eq!(
            runtime.release_irqs_for_passthrough(),
            Err(BlockError::TimedOut)
        );
        assert!(queue_owner.upgrade().is_some());
        assert!(!log.lock().unwrap().contains(&"irq_disable_sync"));
        let Err(rejected) = handle.submit_owned(flush_request(RequestFlags::NOWAIT)) else {
            panic!("drain timeout reopened admission");
        };
        assert_eq!(rejected.error, BlkError::Io);
    }
    drop(sender);
    assert_eq!(runtime.release_irqs_for_passthrough(), Ok(1));
    assert!(queue_owner.upgrade().is_none());
}

#[cfg(feature = "cache")]
#[test]
fn cancelled_read_keeps_mapping_until_dma_returns_or_queue_is_quarantined() {
    use crate::{BlockDevice, block::NativeHandleBlockDevice};

    struct Mapping(AtomicUsize);
    impl crate::IoRetention for Mapping {
        fn quarantined(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    for omit in [false, true] {
        configure_test_irq_registrar(Arc::new(std::sync::Mutex::new(Vec::new())));
        let (device, accepted, queue) = passthrough_device(batching_queue_info(), omit);
        let runtime = BlockRuntime::from_rdif_devices([device]);
        let handle = &runtime.devices()[0];
        let io = NativeHandleBlockDevice::new(handle.clone())
            .async_io()
            .unwrap();
        let mapping = Arc::new(Mapping(AtomicUsize::new(0)));
        let weak = Arc::downgrade(&mapping);
        let mut out = [0; 512];
        let mut read = io.read_retained(0, &mut out, Some(mapping));
        assert!(poll_once(read.as_mut()).is_pending());
        assert_eq!(
            accepted.recv_timeout(Duration::from_secs(1)).unwrap(),
            BatchingQueueEvent::Accepted {
                count: 1,
                pending: 1
            }
        );
        drop(read);
        assert_eq!(weak.upgrade().unwrap().0.load(Ordering::Relaxed), 0);
        handle.inner.mark_failed();
        let result = runtime.release_irqs_for_passthrough();
        if omit {
            assert_eq!(result, Err(BlockError::Io));
            assert!(queue.upgrade().is_some());
            assert_eq!(weak.upgrade().unwrap().0.load(Ordering::Relaxed), 1);
        } else {
            assert_eq!(result, Ok(1));
            assert!(weak.upgrade().is_none());
        }
    }
}

#[test]
fn passthrough_requires_the_queue_to_return_accepted_reads() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    for omit_shutdown_completions in [false, true] {
        configure_test_irq_registrar(Arc::new(std::sync::Mutex::new(Vec::new())));
        let (device, accepted, queue_owner) =
            passthrough_device(batching_queue_info(), omit_shutdown_completions);
        let runtime = BlockRuntime::from_rdif_devices([device]);
        let handle = &runtime.devices()[0];
        let mut submit =
            core::pin::pin!(handle.submit_owned_async(read_request(0, batching_queue_info())));
        let Poll::Ready(Ok(subscription)) = poll_once(submit.as_mut()) else {
            panic!("the first read must enter the empty submission channel");
        };
        assert_eq!(
            accepted.recv_timeout(Duration::from_secs(1)).unwrap(),
            BatchingQueueEvent::Accepted {
                count: 1,
                pending: 1
            }
        );
        let mut completion = core::pin::pin!(subscription.recv_async());
        // A failed device cannot complete via IRQ. Forced teardown must still
        // account for the read after the IRQ synchronization retry.
        handle.inner.mark_failed();
        TEST_IRQ_FAIL_SYNCHRONIZE.store(true, Ordering::Release);
        let first = runtime.release_irqs_for_passthrough();
        TEST_IRQ_FAIL_SYNCHRONIZE.store(false, Ordering::Release);
        assert_eq!(first, Err(BlockError::Io));
        assert!(poll_once(completion.as_mut()).is_pending());
        let mut late =
            core::pin::pin!(handle.submit_owned_async(read_request(1, batching_queue_info())));
        let Poll::Ready(Err(rejected)) = poll_once(late.as_mut()) else {
            panic!("teardown must close admission even when IRQ synchronization fails");
        };
        assert_eq!(rejected.error, BlkError::Io);
        drop(crate::block::runtime::dma::complete_without_submit(
            rejected.into_request().data,
        ));

        let result = runtime.release_irqs_for_passthrough();
        let Poll::Ready(completed) = poll_once(completion.as_mut()) else {
            panic!("the worker exited without resolving the accepted read");
        };
        assert_eq!(completed.result, Err(BlkError::Io));
        assert_eq!(handle.io_stats().inflight, 0);
        if omit_shutdown_completions {
            assert_eq!(result, Err(BlockError::Io));
            assert_eq!(runtime.release_irqs_for_passthrough(), Err(BlockError::Io));
            assert!(completed.data.is_none());
            assert!(
                queue_owner.upgrade().is_some(),
                "lost DMA must remain quarantined"
            );
        } else {
            assert_eq!(result, Ok(1));
            assert_eq!(runtime.release_irqs_for_passthrough(), Ok(0));
            assert_eq!(completed.data.unwrap().len().get(), 512);
            assert!(queue_owner.upgrade().is_none());
        }
    }
}

#[test]
fn async_reads_respect_single_hardware_inflight_slot_and_return_dma() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    configure_test_irq_registrar(log);

    let mut reported_info = batching_queue_info();
    reported_info.limits.max_inflight = 1;
    reported_info.limits.max_submit_batch = 1;
    let counters = Arc::new(BatchingQueueCounters::default());
    let (event_tx, event_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let controller = BatchingReadController {
        queue: Some(BatchingReadQueue {
            counters: Arc::clone(&counters),
            reported_info,
            next_id: 0,
            pending: Vec::new(),
            fail_next_drain: false,
            probe: Some(BatchingQueueProbe {
                events: event_tx,
                release_first_submission: Some(release_rx),
                omit_shutdown_completions: false,
            }),
        }),
    };
    let irq = IrqId::new(IrqDomainId(1), HwIrq(18));
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "async-single-inflight",
        [BlockIrqSource { source_id: 0, irq }],
        Box::new(controller),
    ))
    .unwrap();
    let mut release_first = ReleaseOnDrop(Some(release_tx));
    let submission_channel = Arc::clone(&handle.inner.cpu_channels.lock_irqsave()[0].channel);

    let mut first_submit = Box::pin(handle.submit_owned_async(read_request(0, reported_info)));
    let first_subscription = match poll_once(first_submit.as_mut()) {
        Poll::Ready(Ok(subscription)) => subscription,
        Poll::Ready(Err(error)) => panic!("first read submission failed: {:?}", error.error),
        Poll::Pending => panic!("empty submission channel rejected the first read"),
    };
    drop(first_submit);
    assert_eq!(
        event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("hardware queue did not accept the first read"),
        BatchingQueueEvent::Accepted {
            count: 1,
            pending: 1,
        }
    );

    let mut second_submit = Box::pin(handle.submit_owned_async(read_request(1, reported_info)));
    let second_subscription = match poll_once(second_submit.as_mut()) {
        Poll::Ready(Ok(subscription)) => subscription,
        Poll::Ready(Err(error)) => panic!("second read submission failed: {:?}", error.error),
        Poll::Pending => panic!("the released software channel did not accept the second read"),
    };
    drop(second_submit);
    assert_eq!(submission_channel.queued_len(), 1);
    let stats = handle.io_stats();
    assert_eq!(
        stats.inflight, 2,
        "software-queued requests must be visible before driver acceptance"
    );
    assert_eq!(stats.reads, 0);
    assert_eq!(
        stats.weighted_ns, 0,
        "snapshots must not bill unfinished request latency"
    );

    let first_wake = Arc::new(WakeCounter::default());
    let first_waker = Waker::from(Arc::clone(&first_wake));
    let mut first_completion = core::pin::pin!(first_subscription.recv_async());
    assert!(matches!(
        poll_with_waker(first_completion.as_mut(), &first_waker),
        Poll::Pending
    ));
    let second_wake = Arc::new(WakeCounter::default());
    let second_waker = Waker::from(Arc::clone(&second_wake));
    let mut second_completion = core::pin::pin!(second_subscription.recv_async());
    assert!(matches!(
        poll_with_waker(second_completion.as_mut(), &second_waker),
        Poll::Pending
    ));

    assert_eq!(
        TEST_IRQ_REGISTRAR.run_registered_action(),
        BlockIrqOutcome::Wake
    );
    release_first.release();
    assert_eq!(
        event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the first latched IRQ did not drain the first read"),
        BatchingQueueEvent::Drained { count: 1 }
    );
    let first = match poll_with_waker(first_completion.as_mut(), &first_waker) {
        Poll::Ready(completed) => completed,
        Poll::Pending => panic!("the first read completion was not published"),
    };
    assert_eq!(first.result, Ok(()));
    assert!(first.data.is_some());
    assert_eq!(first.data.as_ref().unwrap().len().get(), 512);
    assert_eq!(second_wake.count(), 0);
    assert!(matches!(
        poll_with_waker(second_completion.as_mut(), &second_waker),
        Poll::Pending
    ));
    assert_eq!(
        event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the second read was not submitted after the first completion"),
        BatchingQueueEvent::Accepted {
            count: 1,
            pending: 1,
        }
    );
    assert_eq!(submission_channel.queued_len(), 0);

    assert_eq!(
        TEST_IRQ_REGISTRAR.run_registered_action(),
        BlockIrqOutcome::Wake
    );
    assert_eq!(
        event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the second IRQ did not drain the second read"),
        BatchingQueueEvent::Drained { count: 1 }
    );
    let second = match poll_with_waker(second_completion.as_mut(), &second_waker) {
        Poll::Ready(completed) => completed,
        Poll::Pending => panic!("the second read completion was not published"),
    };
    assert_eq!(second.result, Ok(()));
    assert!(second.data.is_some());
    assert_eq!(second.data.as_ref().unwrap().len().get(), 512);
    assert_ne!(first.id, second.id);
    assert_eq!(counters.submitted.load(Ordering::Acquire), 2);
    assert_eq!(counters.peak_pending.load(Ordering::Acquire), 1);
    drop(first);
    drop(second);
    assert_eq!(handle.shutdown(), 1);
}

#[cfg(feature = "cache")]
#[test]
fn async_region_keeps_admitted_volume_until_device_completion() {
    use crate::{
        BlockDevice, BlockRegion, RegionBlockDevice, VolumeAccess, block::NativeHandleBlockDevice,
    };
    crate::os::task::install_test_runtime_ops();
    let handle = async_submission_handle();
    // Like the cancellation test above, keep the worker off this channel
    // so the exact terminal completion can be supplied by this test.
    let original = handle.inner.cpu_channels.lock_irqsave()[0].clone();
    let channel = original.hctx.new_submission_channel().unwrap();
    handle.inner.cpu_channels.lock_irqsave()[0] = CpuSubmissionChannel {
        hctx: original.hctx.clone(),
        channel: channel.clone(),
    };
    let region = BlockRegion {
        start_lba: 4,
        end_lba: 8,
    };
    let descriptor = handle.describe_volume(region).unwrap();
    let acquire = || {
        handle
            .access_domain()
            .open(&descriptor, VolumeAccess::ReadWrite)
    };
    let device = NativeHandleBlockDevice::with_owner(handle.clone(), acquire().unwrap());
    let io = RegionBlockDevice::new(device, region).async_io().unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(
        io.write(4, &[1; 512]).as_mut().poll(&mut cx),
        Poll::Ready(Err(BlockError::InvalidRequest))
    );
    assert_eq!(
        io.write(0, &[1; 511]).as_mut().poll(&mut cx),
        Poll::Ready(Err(BlockError::InvalidRequest))
    );
    let mut write = io.write(1, &[2; 512]);
    assert!(write.as_mut().poll(&mut cx).is_pending());
    drop(write);
    drop(io);
    assert!(matches!(acquire(), Err(BlockError::ResourceBusy)));
    let submitted = channel.try_recv().unwrap();
    assert_eq!(submitted.request.lba, 5);
    assert_eq!(submitted.request.op, RequestOp::Write);
    let data = submitted.request.data.map(|d| d.complete_without_device());
    handle.inner.request_completed(RequestOp::Write);
    submitted
        .completion
        .complete(CompletedRequest::new(RequestId::new(1), Ok(()), data));
    assert!(acquire().is_ok());
    handle.inner.cpu_channels.lock_irqsave()[0] = original;
    let _ = handle.shutdown();
}
