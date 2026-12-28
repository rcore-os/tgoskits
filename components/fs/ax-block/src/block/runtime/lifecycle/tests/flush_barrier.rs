use super::*;

pub(super) fn barrier_test_inner() -> Arc<DeviceInner> {
    let ops = runtime_ops().unwrap();
    let controller_notification = ops.notification();
    Arc::new(DeviceInner {
        access: crate::access::AccessDomain::new(),
        name: String::from("barrier-test"),
        io_metrics: Arc::default(),
        device_info: RawSpinLock::new_initialized(DeviceInfoEpoch::new(test_queue_info().device)),
        max_io_queues: 1,
        irq_sources: Vec::new(),
        hctxs: RawSpinLock::new_initialized(Vec::new()),
        detached_queues: RawSpinLock::new_initialized(Vec::new()),
        cpu_channels: RawSpinLock::new_initialized(Vec::new()),
        irq_registrations: RawSpinLock::new_initialized(Vec::new()),
        controller: Arc::new(ControllerPort {
            commands: BoundedChannel::with_item_notification(
                1,
                Arc::clone(&controller_notification),
            )
            .unwrap(),
            notification: controller_notification,
            irq_latches: RawSpinLock::new_initialized(Vec::new()),
            terminal_confirmed: AtomicBool::new(false),
            controller_owner: RawSpinLock::new_initialized(None),
        }),
        controller_thread: RawSpinLock::new_initialized(None),
        state: AtomicU8::new(DEVICE_READY),
        accepting: AtomicBool::new(true),
        retained: RawSpinLock::new_initialized(None),
        data_gate_waiters: TaskWaiters::new_initialized(),
        flush_gate_waiters: TaskWaiters::new_initialized(),
        data_drain_waiters: TaskWaiters::new_initialized(),
        admission_async_waiters: AsyncWaiters::new(),
        admission_wait_hook: RawSpinLock::new_initialized(None),
        state_notification: ops.notification(),
        lifecycle_gate: RawSpinLock::new_initialized(LifecycleGateState {
            phase: DevicePhase::Ready,
            teardown_stage: TeardownStage::Idle,
            submission_ready_hctx_count: 0,
            active_data: 0,
            flush_active: false,
            teardown_in_progress: false,
            terminal_teardown_error: None,
        }),
        shutdown_waiters: TaskWaiters::new_initialized(),
        member_id: None,
        group_owner: None,
    })
}

#[test]
fn flush_barrier_waits_for_prior_data_and_holds_later_data() {
    for prior_op in [RequestOp::Write, RequestOp::WriteZeroes] {
        crate::os::task::install_test_runtime_ops();
        let inner = barrier_test_inner();
        inner
            .enter_data_submissions(1, SubmissionAdmission::Blocking)
            .unwrap();

        let (entered, waiting) = mpsc::channel();
        let draining = entered.clone();
        inner
            .data_drain_waiters
            .set_waiting_hook(move || draining.send(()).unwrap());
        inner
            .data_gate_waiters
            .set_waiting_hook(move || entered.send(()).unwrap());
        let flush_inner = Arc::clone(&inner);
        let (flush_tx, flush_rx) = mpsc::channel();
        let flush_thread = thread::spawn(move || {
            flush_inner
                .begin_flush_barrier(SubmissionAdmission::Blocking)
                .unwrap();
            flush_tx.send(()).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(inner.lifecycle_gate.lock_irqsave().flush_active);

        let later_inner = Arc::clone(&inner);
        let (later_tx, later_rx) = mpsc::channel();
        let later_thread = thread::spawn(move || {
            later_inner
                .enter_data_submissions(1, SubmissionAdmission::Blocking)
                .unwrap();
            later_tx.send(()).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(flush_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(later_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        inner.request_completed(prior_op);
        flush_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(later_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        inner.request_completed(RequestOp::Flush);
        later_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        inner.request_completed(RequestOp::Read);
        flush_thread.join().unwrap();
        later_thread.join().unwrap();
    }
}

#[test]
fn nowait_admission_never_sleeps_behind_flush_barrier() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().flush_active = true;

    assert_eq!(
        inner.enter_data_submissions(1, SubmissionAdmission::Nowait),
        Err(BlkError::Retry)
    );
    assert_eq!(inner.lifecycle_gate.lock_irqsave().active_data, 0);

    inner.lifecycle_gate.lock_irqsave().flush_active = false;
    inner.lifecycle_gate.lock_irqsave().active_data = 1;
    assert_eq!(
        inner.begin_flush_barrier(SubmissionAdmission::Nowait),
        Err(BlkError::Retry)
    );
    assert!(!inner.lifecycle_gate.lock_irqsave().flush_active);
}

#[test]
fn flush_completion_wakes_every_blocked_data_submitter() {
    crate::os::task::install_test_runtime_ops();
    let inner = barrier_test_inner();
    inner.lifecycle_gate.lock_irqsave().flush_active = true;

    let (done_tx, done_rx) = mpsc::channel();
    let mut joins = Vec::new();
    let (entered, waiting) = mpsc::channel();
    for _ in 0..3 {
        let entered = entered.clone();
        inner
            .data_gate_waiters
            .set_waiting_hook(move || entered.send(()).unwrap());
        let waiter = Arc::clone(&inner);
        let done_tx = done_tx.clone();
        joins.push(thread::spawn(move || {
            waiter
                .enter_data_submissions(1, SubmissionAdmission::Blocking)
                .unwrap();
            done_tx.send(()).unwrap();
        }));
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    drop(done_tx);
    assert_eq!(inner.data_gate_waiters.len(), 3);

    inner.request_completed(RequestOp::Flush);
    for _ in 0..3 {
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    }
    for _ in 0..3 {
        inner.request_completed(RequestOp::Read);
    }
    for join in joins {
        join.join().unwrap();
    }
}
