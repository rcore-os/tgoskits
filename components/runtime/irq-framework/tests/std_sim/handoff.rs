use super::*;

#[test]
fn pending_edge_survives_a_higher_priority_synchronization_ipi() {
    let ops = MockOps::with_cpus(2);
    let old = CpuId(0);
    let new = CpuId(1);
    ops.set_current_cpu(new.0);
    let registry = Registry::new(ops.clone());
    let line = irq(63);
    let calls = Arc::new(AtomicUsize::new(0));
    let owner = registry
        .request(
            line,
            count_request(&calls).placement(IrqPlacement::Fixed(old)),
        )
        .unwrap();

    // A higher priority IPI can complete while the edge is still pending
    // on the old CPU. No dispatch has acquired a software reference yet.
    *ops.inner.pending.lock().unwrap() = Some((line, old));
    let status = registry.status(owner).unwrap();
    assert!(status.pending && !status.in_service);
    assert_eq!(status.in_flight, 0);
    let migrate = || registry.set_affinity(owner, IrqPlacement::Fixed(new));
    assert_eq!(migrate(), Err(IrqError::Busy));
    assert_eq!(registry.free(owner), Err(IrqError::Busy));
    assert_eq!(registry.affinity(owner), Ok(IrqAffinity::Fixed(old)));
    assert_eq!(ops.target(line), IrqAffinity::Fixed(old));
    assert!(ops.enabled(line, None));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let (irq, receiver) = ops.inner.pending.lock().unwrap().take().unwrap();
    assert_eq!(
        registry.dispatch(irq, receiver, IrqOrigin::Kernel).called,
        1
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    migrate().unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Fixed(new));
    assert_eq!(registry.dispatch(line, old, IrqOrigin::Kernel).called, 0);
    assert_eq!(registry.dispatch(line, new, IrqOrigin::Kernel).called, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    registry.free(owner).unwrap();
}

#[test]
fn failed_migration_drains_acknowledged_and_queued_events_before_restoring() {
    let ops = MockOps::with_cpus(3);
    ops.set_current_cpu(2);
    let registry = Registry::new(ops.clone());
    let line = irq(59);
    let calls = Arc::new(AtomicUsize::new(0));
    let owner = registry
        .request(
            line,
            count_request(&calls).placement(IrqPlacement::Fixed(CpuId(0))),
        )
        .unwrap();
    let temporary = IrqAffinity::Fixed(CpuId(1));
    let enable = OpCall::SetEnabled {
        irq: 59,
        cpu: None,
        enabled: true,
    };
    ops.clear_calls();
    ops.fail(enable, IrqError::Controller);
    thread::scope(|scope| {
        let unmask = ops.pause_at(enable);
        let migration = scope.spawn(|| {
            ops.finish_control(registry.set_affinity(owner, IrqPlacement::Fixed(CpuId(1))))
        });
        unmask.wait();
        assert!(ops.enabled(line, None));
        assert_eq!(ops.target(line), temporary);
        // CPU 1 has a claim, but no Registry reference yet.
        let sync = ops.pause_at(OpCall::Synchronize(CpuId(1)));
        unmask.resume();
        let reached = sync.reached_before_return();
        let event = registry.dispatch(line, CpuId(1), IrqOrigin::Kernel);
        assert_eq!(
            event.called, 1,
            "the temporary receiver lost an acknowledged edge"
        );
        assert!(reached);
        assert!(!ops.enabled(line, None));
        assert_eq!(ops.target(line), temporary);
        for cpu in [CpuId(0), CpuId(1)] {
            assert_eq!(registry.close_global_target(cpu), Err(IrqError::Busy));
        }

        // A second event retains the action until physical completion, even
        // if the first attempt to acknowledge the controller fails.
        assert!(matches!(
            registry.publish_threaded(line, CpuId(1), DeferredActivation::Active(7)),
            Ok(ThreadedRoute::Queued(CpuId(1)))
        ));
        let drain = ops.pause_at(OpCall::WaitForDispatch);
        sync.resume();
        drain.wait();
        ops.set_current_cpu(1);
        let (token, _) = registry.take_threaded(CpuId(1)).unwrap();
        let Err((token, ())) = token.run(|| Err(())) else {
            panic!("missing retained token")
        };
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let retry = ops.pause_at(OpCall::WaitForDispatch);
        drain.resume();
        retry.wait();
        assert_eq!(ops.target(line), temporary);
        assert_eq!(
            registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
            0
        );
        assert!(token.run(|| Ok::<_, ()>(())).is_ok());
        retry.resume();
        assert_eq!(migration.join().unwrap(), Err(IrqError::Controller));
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(registry.affinity(owner), Ok(IrqAffinity::Fixed(CpuId(0))));
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(0)));
    assert!(ops.enabled(line, None));
    let writes: Vec<_> = ops
        .calls()
        .into_iter()
        .filter(|op| !matches!(op, OpCall::IsEnabled { .. } | OpCall::Reachable(_)))
        .collect();
    let mask = OpCall::SetEnabled {
        irq: 59,
        cpu: None,
        enabled: false,
    };
    assert_eq!(
        writes,
        [
            mask,
            OpCall::Synchronize(CpuId(0)),
            OpCall::SetAffinity {
                irq: line,
                affinity: temporary
            },
            enable,
            mask,
            OpCall::Synchronize(CpuId(1)),
            OpCall::SetAffinity {
                irq: line,
                affinity: IrqAffinity::Fixed(CpuId(0))
            },
            enable,
        ]
    );
    registry.free(owner).unwrap();
}

#[test]
fn last_global_free_fences_claims_before_same_cpu_reuse() {
    for disabled in [false, true] {
        let ops = MockOps::with_cpus(2);
        ops.set_current_cpu(1);
        let registry = Registry::new(ops.clone());
        let line = irq(60);
        let a = Arc::new(AtomicUsize::new(0));
        let b = Arc::new(AtomicUsize::new(0));
        let request = |calls| count_request(calls).placement(IrqPlacement::Fixed(CpuId(0)));
        let first = registry.request(line, request(&a)).unwrap();
        if disabled {
            registry.disable(first).unwrap();
        }
        let next = thread::scope(|scope| {
            let sync = ops.pause_at(OpCall::Synchronize(CpuId(0)));
            let release = scope.spawn(|| ops.finish_control(registry.free(first)));
            let paused = sync.reached_before_return();
            let replacement = registry.request(line, request(&b));
            // The event was acknowledged by CPU 0 before free (or disable).
            registry.dispatch(line, CpuId(0), IrqOrigin::Kernel);
            assert_eq!(b.load(Ordering::SeqCst), 0, "old claim reached a new owner");
            assert_eq!(a.load(Ordering::SeqCst), usize::from(!disabled));
            assert!(paused && !ops.enabled(line, None));
            assert_eq!(replacement, Err(IrqError::Busy));
            assert_eq!(registry.close_global_target(CpuId(0)), Err(IrqError::Busy));
            sync.resume();
            release.join().unwrap().unwrap();
            registry.request(line, request(&b)).unwrap()
        });
        assert_eq!(
            registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
            1
        );
        assert_eq!(b.load(Ordering::SeqCst), 1);
        assert_eq!(registry.enable(first), Err(IrqError::NotFound));
        registry.free(next).unwrap();
    }
}

#[test]
fn unchanged_route_keeps_dispatch_open_on_entry_timeout() {
    let ops = MockOps::with_cpus(3);
    ops.set_current_cpu(2);
    let registry = Registry::new(ops.clone());
    let line = irq(61);
    let owner = registry
        .request(
            line,
            IrqRequest::new(|_| IrqReturn::Handled).placement(IrqPlacement::Fixed(CpuId(0))),
        )
        .unwrap();
    for free in [false, true] {
        ops.fail(OpCall::Synchronize(CpuId(0)), IrqError::Timeout);
        thread::scope(|scope| {
            let enable = ops.pause_at(OpCall::SetEnabled {
                irq: 61,
                cpu: None,
                enabled: true,
            });
            let control = scope.spawn(|| {
                ops.finish_control(if free {
                    registry.free(owner)
                } else {
                    registry.set_affinity(owner, IrqPlacement::Fixed(CpuId(1)))
                })
            });
            assert!(enable.reached_before_return());
            assert_eq!(
                registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
                1
            );
            enable.resume();
            assert_eq!(control.join().unwrap(), Err(IrqError::Timeout));
        });
        assert!(registry.status(owner).unwrap().action_enabled);
        assert!(ops.enabled(line, None));
        assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(0)));
    }
    registry.free(owner).unwrap();
}

#[test]
fn first_registration_synchronizes_unmanaged_receivers_before_install() {
    let ops = MockOps::with_cpus(3);
    let line = irq(62);
    ops.set_line_enabled(62, None, false);
    let registry = Registry::with_housekeeping(ops.clone(), CpuMask::first_n(2), CpuId(0)).unwrap();
    let request =
        || IrqRequest::new(|_| IrqReturn::Handled).placement(IrqPlacement::Fixed(CpuId(1)));
    let outside = OpCall::Synchronize(CpuId(2));
    ops.fail(outside, IrqError::Timeout);
    assert_eq!(registry.request(line, request()), Err(IrqError::Timeout));
    assert_eq!(ops.target(line), IrqAffinity::Any);
    assert!(!ops.enabled(line, None));
    thread::scope(|scope| {
        let sync = ops.pause_at(outside);
        let install = scope.spawn(|| registry.request(line, request()));
        sync.wait();
        assert_eq!(registry.close_global_target(CpuId(2)), Err(IrqError::Busy));
        assert_eq!(
            registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
            0
        );
        sync.resume();
        let owner = install.join().unwrap().unwrap();
        registry.close_global_target(CpuId(2)).unwrap();
        registry.free(owner).unwrap();
    });
}

#[test]
fn device_teardown_keeps_failed_release_until_the_line_can_be_reused() {
    let ops = MockOps::with_cpus(2);
    let registry = Registry::new(ops.clone());
    let line = irq(63);
    let old = CpuId(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let fixed = |cpu| {
        count_request(&calls)
            .share_mode(ShareMode::Shared)
            .placement(IrqPlacement::Fixed(cpu))
            .auto_enable(AutoEnable::No)
    };
    let owner = registry.request(line, fixed(old)).unwrap();
    registry.enable(owner).unwrap();
    *ops.inner.pending.lock().unwrap() = Some((line, old));
    registry.disable(owner).unwrap();
    registry.synchronize(owner).unwrap();
    assert_eq!(registry.retire(owner), Err(IrqError::Busy));
    assert_eq!(registry.close_global_target(old), Err(IrqError::Busy));
    assert_eq!(registry.request(line, fixed(CpuId(0))), Err(IrqError::Busy));
    assert_eq!(Arc::strong_count(&calls), 2);

    // The device owner is gone. Reopening this line must finish its release
    // without passing the old handle to the replacement device.
    ops.inner.pending.lock().unwrap().take();
    let next = registry.request(line, fixed(CpuId(0))).unwrap();
    assert_eq!(registry.affinity(owner), Err(IrqError::NotFound));
    registry.close_global_target(old).unwrap();
    assert_eq!(Arc::strong_count(&calls), 2);
    ops.fail(OpCall::Synchronize(CpuId(0)), IrqError::Timeout);
    assert_eq!(registry.retire(next), Err(IrqError::Timeout));
    registry.retry_retired(line).unwrap();
    registry.close_global_target(CpuId(0)).unwrap();
    assert_eq!(Arc::strong_count(&calls), 1);
}
