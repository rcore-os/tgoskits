use super::*;

#[test]
fn boxed_callback_persists_captured_state() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();

    registry
        .request(
            irq(46),
            IrqRequest::new(move |ctx| {
                assert_eq!(ctx.irq, irq(46));
                callback_calls.fetch_add(1, Ordering::SeqCst);
                IrqReturn::Wake
            }),
        )
        .unwrap();

    let first = registry.dispatch(irq(46), CpuId(0), IrqOrigin::Kernel);
    let second = registry.dispatch(irq(46), CpuId(0), IrqOrigin::Kernel);

    assert!(first.handled);
    assert!(first.wake);
    assert_eq!(first.called, 1);
    assert!(second.handled);
    assert!(second.wake);
    assert_eq!(second.called, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn boxed_callback_rejects_concurrent_execution() {
    let registry = Registry::new(MockOps::with_cpus(1));

    let err = registry
        .request(
            irq(47),
            IrqRequest::new(|_| IrqReturn::Handled).execution(IrqExecution::Concurrent),
        )
        .unwrap_err();

    assert_eq!(err, IrqError::Busy);
}

#[test]
fn boxed_callback_is_non_reentrant() {
    check_nested_dispatch(irq(48), |request| request);
}

#[test]
fn dynamic_shared_actions_all_dispatch() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops);
    let mut counters = Vec::new();

    for _ in 0..64 {
        counters.push(Arc::new(AtomicUsize::new(0)));
        let counter = counters.last().unwrap();
        registry
            .request(irq(7), count_request(counter).share_mode(ShareMode::Shared))
            .unwrap();
    }

    let outcome = registry.dispatch(irq(7), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert!(!outcome.wake);
    assert_eq!(outcome.called, 64);
    assert!(
        counters
            .iter()
            .all(|counter| counter.load(Ordering::SeqCst) == 1)
    );
}

#[test]
fn shared_dispatch_does_not_short_circuit_on_handled() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let handled_counter = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::new(AtomicUsize::new(0));

    registry
        .request(
            irq(22),
            count_request(&handled_counter).share_mode(ShareMode::Shared),
        )
        .unwrap();
    registry
        .request(
            irq(22),
            wake_request(&wake_counter).share_mode(ShareMode::Shared),
        )
        .unwrap();

    let outcome = registry.dispatch(irq(22), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert!(outcome.wake);
    assert_eq!(outcome.called, 2);
    assert_eq!(handled_counter.load(Ordering::SeqCst), 1);
    assert_eq!(wake_counter.load(Ordering::SeqCst), 1);
}

#[test]
fn disabled_or_freed_shared_action_is_skipped_but_peers_run() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let disabled_or_freed = Arc::new(AtomicUsize::new(0));
    let peer = Arc::new(AtomicUsize::new(0));

    let disabled_or_freed_handle = registry
        .request(
            irq(23),
            count_request(&disabled_or_freed).share_mode(ShareMode::Shared),
        )
        .unwrap();
    registry
        .request(irq(23), count_request(&peer).share_mode(ShareMode::Shared))
        .unwrap();

    registry.disable(disabled_or_freed_handle).unwrap();
    let outcome = registry.dispatch(irq(23), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert!(!outcome.wake);
    assert_eq!(outcome.called, 1);
    assert_eq!(disabled_or_freed.load(Ordering::SeqCst), 0);
    assert_eq!(peer.load(Ordering::SeqCst), 1);

    registry.enable(disabled_or_freed_handle).unwrap();
    ops.clear_calls();
    registry.free(disabled_or_freed_handle).unwrap();
    assert!(ops.calls().is_empty());
    assert!(ops.enabled(irq(23), None));
    let outcome = registry.dispatch(irq(23), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert!(!outcome.wake);
    assert_eq!(outcome.called, 1);
    assert_eq!(disabled_or_freed.load(Ordering::SeqCst), 0);
    assert_eq!(peer.load(Ordering::SeqCst), 2);
}

#[test]
fn global_shared_actions_keep_independent_execution_contracts() {
    let registry = Registry::new(MockOps::with_cpus(2));
    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));

    registry
        .request(irq(44), count_request(&first).share_mode(ShareMode::Shared))
        .unwrap();

    let counter = second.clone();
    registry
        .request(
            irq(44),
            IrqRequest::new_concurrent(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                IrqReturn::Handled
            })
            .share_mode(ShareMode::Shared),
        )
        .unwrap();

    let outcome = registry.dispatch(irq(44), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert_eq!(outcome.called, 2);
    assert_eq!(first.load(Ordering::SeqCst), 1);
    assert_eq!(second.load(Ordering::SeqCst), 1);
}

fn paused_request() -> (IrqRequest, Rendezvous, Arc<AtomicUsize>) {
    let (entered, observed) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let request = IrqRequest::new(move |_| {
        // An unexpected nested callback must return so the controller can
        // release the first one and report the extra invocation.
        if count.fetch_add(1, Ordering::SeqCst) == 0 && entered.send(()).is_ok() {
            let _ = release.recv();
        }
        IrqReturn::Handled
    });
    (
        request,
        Rendezvous {
            entered: observed,
            release: resume,
        },
        calls,
    )
}

#[test]
fn free_waits_for_inflight_dispatch_and_detaches_action() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let (request, pause, calls) = paused_request();
    let handle = registry.request(irq(11), request).unwrap();

    thread::scope(|scope| {
        let dispatch = scope.spawn(|| registry.dispatch(irq(11), CpuId(0), IrqOrigin::Kernel));
        pause.wait();
        let wait = ops.pause_at(OpCall::WaitForDispatch);
        let control = scope.spawn(|| registry.free(handle));
        wait.wait();
        let waiting = !control.is_finished();
        pause.resume();
        wait.resume();
        let outcome = dispatch.join().unwrap();
        control.join().unwrap().unwrap();
        assert!(waiting && outcome.handled);
    });

    let outcome = registry.dispatch(irq(11), CpuId(0), IrqOrigin::Kernel);
    assert!(!outcome.handled);
    assert_eq!(outcome.called, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn non_reentrant_action_skips_nested_dispatch() {
    check_nested_dispatch(irq(44), |request| {
        request.execution(IrqExecution::NonReentrant)
    });
}

fn check_nested_dispatch(line: IrqId, configure: impl FnOnce(IrqRequest) -> IrqRequest) {
    let registry = Registry::new(MockOps::with_cpus(1));
    let (request, pause, calls) = paused_request();
    registry.request(line, configure(request)).unwrap();
    let (nested, outcome) = thread::scope(|scope| {
        let dispatch = scope.spawn(|| registry.dispatch(line, CpuId(0), IrqOrigin::Kernel));
        pause.wait();
        let nested = registry.dispatch(line, CpuId(0), IrqOrigin::Kernel);
        pause.resume();
        (nested, dispatch.join().unwrap())
    });
    assert!(!nested.handled);
    assert_eq!(nested.called, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(outcome.handled);
    assert_eq!(outcome.called, 1);
}

#[test]
fn synchronize_waits_for_inflight_dispatch() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let (request, pause, _) = paused_request();
    let handle = registry.request(irq(45), request).unwrap();

    thread::scope(|scope| {
        let dispatch = scope.spawn(|| registry.dispatch(irq(45), CpuId(0), IrqOrigin::Kernel));
        pause.wait();
        let wait = ops.pause_at(OpCall::WaitForDispatch);
        let control = scope.spawn(|| registry.synchronize(handle));
        wait.wait();
        let waiting = !control.is_finished();
        pause.resume();
        wait.resume();
        let outcome = dispatch.join().unwrap();
        control.join().unwrap().unwrap();
        assert!(waiting && outcome.handled);
    });
}

#[test]
fn handler_can_report_wake_outcome() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let counter = Arc::new(AtomicUsize::new(0));

    registry
        .request(
            irq(15),
            wake_request(&counter).share_mode(ShareMode::Shared),
        )
        .unwrap();

    let outcome = registry.dispatch(irq(15), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert!(outcome.wake);
    assert_eq!(outcome.called, 1);
}

fn queue_message(registry: &Registry<MockOps>, line: IrqId) {
    assert!(matches!(
        registry.publish_threaded(line, CpuId(0), DeferredActivation::Message),
        Ok(ThreadedRoute::Queued(CpuId(0)))
    ));
}

fn run_message(registry: &Registry<MockOps>) -> usize {
    let (invocation, activation) = registry.take_threaded(CpuId(0)).unwrap();
    assert_eq!(activation, DeferredActivation::Message);
    invocation.run(|| Ok::<_, ()>(())).ok().unwrap().called
}

#[test]
fn shared_append_retries_after_pending_messages_without_crossing_generations() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let line = irq(52);
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let shared = |counter| count_request(counter).share_mode(ShareMode::Shared);
    let owner = registry.request(line, shared(&a)).unwrap();
    ops.clear_calls();
    queue_message(&registry, line);
    for auto in [AutoEnable::Yes, AutoEnable::No] {
        assert_eq!(
            registry.request(line, shared(&b).auto_enable(auto)),
            Err(IrqError::Busy)
        );
    }
    assert!(ops.calls().is_empty());
    assert_eq!(Arc::strong_count(&b), 1);
    assert_eq!(run_message(&registry), 1);
    let peer = registry.request(line, shared(&b)).unwrap();
    queue_message(&registry, line);
    assert_eq!(run_message(&registry), 2);
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (2, 1));
    assert!(registry.take_threaded(CpuId(0)).is_none());
    registry.synchronize(owner).unwrap();
    registry.free(peer).unwrap();
    registry.free(owner).unwrap();
    let reused = registry.request(line, count_request(&a)).unwrap();
    registry.free(reused).unwrap();
}

#[test]
fn only_queued_messages_block_append_and_taken_calls_keep_their_head() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let line = irq(53);
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let shared = |counter| count_request(counter).share_mode(ShareMode::Shared);
    let owner = registry.request(line, shared(&a)).unwrap();
    queue_message(&registry, line);
    queue_message(&registry, line);
    assert_eq!(run_message(&registry), 1);
    assert_eq!(registry.request(line, shared(&b)), Err(IrqError::Busy));
    let (last, _) = registry.take_threaded(CpuId(0)).unwrap();
    let peer = registry.request(line, shared(&b)).unwrap();
    queue_message(&registry, line);
    assert_eq!(last.run(|| Ok::<_, ()>(())).ok().unwrap().called, 1);
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (2, 0));
    assert_eq!(run_message(&registry), 2);
    assert!(registry.take_threaded(CpuId(0)).is_none());
    registry.synchronize(peer).unwrap();
    registry.free(owner).unwrap();
    registry.free(peer).unwrap();
}

#[test]
fn message_between_reservation_and_install_blocks_shared_append() {
    let ops = MockOps::with_cpus(1);
    let registry = Arc::new(Registry::new(ops.clone()));
    let line = irq(54);
    let shared = || IrqRequest::new(|_| IrqReturn::Handled).share_mode(ShareMode::Shared);
    let owner = registry.request(line, shared()).unwrap();
    let weak = Arc::downgrade(&registry);
    *ops.inner.on_unlock.lock().unwrap() = Some(Box::new(move || {
        let registry = weak.upgrade().unwrap();
        // Re-enabling an enabled action is a no-op until the descriptor
        // becomes reserved. Use that boundary, independent of lock counts.
        if registry.enable(owner) == Err(IrqError::Busy) {
            queue_message(&registry, line);
            return true;
        }
        false
    }));
    assert_eq!(registry.request(line, shared()), Err(IrqError::Busy));
    assert_eq!(run_message(&registry), 1);
    let peer = registry.request(line, shared()).unwrap();
    registry.free(peer).unwrap();
    registry.free(owner).unwrap();
}
