use super::*;

#[test]
fn request_restores_enabled_line_without_hal_enable() {
    let ops = MockOps::with_cpus(3);
    // An unrestricted default still has to fence online entries on a
    // controller which cannot enumerate individual CPU destinations.
    ops.fail(OpCall::Reachable(irq(30)), IrqError::Unsupported);
    ops.set_online(1, false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry.request(irq(30), count_request(&counter)).unwrap();

    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled { irq: 30, cpu: None },
            OpCall::Reachable(irq(30)),
            OpCall::SetEnabled {
                irq: 30,
                cpu: None,
                enabled: false,
            },
            OpCall::Synchronize(CpuId(0)),
            OpCall::Synchronize(CpuId(2)),
            OpCall::SetEnabled {
                irq: 30,
                cpu: None,
                enabled: true,
            },
        ]
    );
    ops.set_unsupported_status(true);
    let status = registry.status(handle).unwrap();
    assert!(status.action_enabled);
    assert!(status.line_enabled);
    assert_eq!(
        registry
            .dispatch(irq(30), CpuId(0), IrqOrigin::Kernel)
            .called,
        1
    );
}

#[test]
fn auto_enable_arms_a_disabled_line_inside_request() {
    let ops = MockOps::with_cpus(1);
    ops.set_line_enabled(31, None, false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry.request(irq(31), count_request(&counter)).unwrap();

    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 31,
        cpu: None,
        enabled: true,
    }));
    ops.set_unsupported_status(true);
    let status = registry.status(handle).unwrap();
    assert!(status.action_enabled);
    assert!(status.line_enabled);
    assert_eq!(
        registry
            .dispatch(irq(31), CpuId(0), IrqOrigin::Kernel)
            .called,
        1
    );
}

#[test]
fn deferred_action_keeps_a_previously_live_line_masked() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(irq(32), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled { irq: 32, cpu: None },
            OpCall::Reachable(irq(32)),
            OpCall::SetEnabled {
                irq: 32,
                cpu: None,
                enabled: false,
            },
            OpCall::Synchronize(CpuId(0)),
        ]
    );
    ops.set_unsupported_status(true);
    let status = registry.status(handle).unwrap();
    assert!(!status.action_enabled);
    assert!(!status.line_enabled);
    assert_eq!(
        registry
            .dispatch(irq(32), CpuId(0), IrqOrigin::Kernel)
            .called,
        0
    );
}

#[test]
fn irq_request_exposes_auto_enable_mode() {
    let counter = Arc::new(AtomicUsize::new(0));

    assert_eq!(count_request(&counter).auto_enable_mode(), AutoEnable::Yes);
    assert_eq!(
        count_request(&counter)
            .auto_enable(AutoEnable::No)
            .auto_enable_mode(),
        AutoEnable::No
    );
    assert_eq!(
        IrqRequest::new(|_| IrqReturn::Handled).auto_enable_mode(),
        AutoEnable::Yes
    );
}

#[test]
fn shared_request_leaves_the_live_line_untouched() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));

    registry
        .request(irq(33), count_request(&first).share_mode(ShareMode::Shared))
        .unwrap();
    ops.clear_calls();

    registry
        .request(
            irq(33),
            count_request(&second).share_mode(ShareMode::Shared),
        )
        .unwrap();

    assert!(ops.calls().is_empty(), "{:?}", ops.calls());
    let outcome = registry.dispatch(irq(33), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert_eq!(outcome.called, 2);
}

#[test]
fn failed_request_rejects_a_conflict_before_touching_the_line() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let first = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));

    registry.request(irq(34), count_request(&first)).unwrap();
    ops.clear_calls();

    let err = registry
        .request(
            irq(34),
            count_request(&rejected).share_mode(ShareMode::Shared),
        )
        .unwrap_err();

    assert_eq!(err, IrqError::Busy);
    assert!(ops.calls().is_empty(), "{:?}", ops.calls());
    assert_eq!(
        registry
            .dispatch(irq(34), CpuId(0), IrqOrigin::Kernel)
            .called,
        1
    );
    assert_eq!(first.load(Ordering::SeqCst), 1);
    assert_eq!(rejected.load(Ordering::SeqCst), 0);
}

#[test]
fn exclusive_and_shared_conflict() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let counter = Arc::new(AtomicUsize::new(0));

    registry
        .request(irq(3), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    let err = registry
        .request(
            irq(3),
            count_request(&counter)
                .share_mode(ShareMode::Shared)
                .auto_enable(AutoEnable::No),
        )
        .unwrap_err();

    assert_eq!(err, IrqError::Busy);
}

#[test]
fn status_queries_controller_state() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(irq(14), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    // Exercise a hardware change independent of the registry's applied state.
    ops.set_line_enabled(14, None, true);
    let status = registry.status(handle).unwrap();
    assert!(!status.action_enabled);
    assert!(status.line_enabled);
    assert!(!status.pending);
    assert!(!status.in_service);
    assert_eq!(status.in_flight, 0);
    assert!(
        ops.calls()
            .contains(&OpCall::IsEnabled { irq: 14, cpu: None })
    );
    assert!(
        ops.calls()
            .contains(&OpCall::IsPending { irq: 14, cpu: None })
    );
    assert!(
        ops.calls()
            .contains(&OpCall::IsInService { irq: 14, cpu: None })
    );
}

#[test]
fn status_uses_framework_line_state_when_controller_status_is_unsupported() {
    let ops = MockOps::with_cpus(1);
    ops.set_unsupported_status(true);
    let registry = Registry::new(ops);
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(irq(20), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    let status = registry.status(handle).unwrap();
    assert!(!status.action_enabled);
    assert!(!status.line_enabled);
    assert!(!status.pending);
    assert!(!status.in_service);

    registry.enable(handle).unwrap();
    let status = registry.status(handle).unwrap();
    assert!(status.action_enabled);
    assert!(status.line_enabled);
    assert!(!status.pending);
    assert!(!status.in_service);
}

#[test]
fn disabling_one_shared_action_keeps_line_enabled_until_last_action() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));

    let first = registry
        .request(irq(16), count_request(&first).share_mode(ShareMode::Shared))
        .unwrap();
    let second = registry
        .request(
            irq(16),
            count_request(&second).share_mode(ShareMode::Shared),
        )
        .unwrap();
    ops.clear_calls();

    registry.disable(first).unwrap();
    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 16,
        cpu: None,
        enabled: false,
    }));

    registry.disable(second).unwrap();
    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 16,
        cpu: None,
        enabled: false,
    }));
}

#[test]
fn free_from_irq_context_is_rejected() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));
    let handle = registry
        .request(irq(16), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    ops.set_in_irq(true);
    assert_eq!(registry.free(handle), Err(IrqError::InIrqContext));
    ops.set_in_irq(false);
    registry.free(handle).unwrap();
}
