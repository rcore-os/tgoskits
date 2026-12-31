use super::*;

#[test]
fn same_hwirq_in_different_domains_are_independent_descriptors() {
    let ops = MockOps::with_cpus(4);
    let registry = Registry::new(ops.clone());
    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));
    let irq_a = domain_irq(TEST_DOMAIN_A, 5);
    let irq_b = domain_irq(TEST_DOMAIN_B, 5);

    ops.limit_targets(irq_a, &[0, 1]);
    ops.limit_targets(irq_b, &[2, 3]);
    let preferred = IrqPlacement::Prefer(CpuId(3));
    let a = registry
        .request(irq_a, count_request(&first).placement(preferred))
        .unwrap();
    let b = registry
        .request(irq_b, count_request(&second).placement(preferred))
        .unwrap();
    assert_eq!(ops.target(irq_a), IrqAffinity::Fixed(CpuId(0)));
    assert_eq!(ops.target(irq_b), IrqAffinity::Fixed(CpuId(3)));
    assert_eq!(registry.affinity(a), Ok(ops.target(irq_a)));
    assert_eq!(registry.affinity(b), Ok(ops.target(irq_b)));

    assert_eq!(
        registry.dispatch(irq_a, CpuId(0), IrqOrigin::Kernel).called,
        1
    );
    assert_eq!(
        registry.dispatch(irq_b, CpuId(3), IrqOrigin::Kernel).called,
        1
    );
    assert_eq!(first.load(Ordering::SeqCst), 1);
    assert_eq!(second.load(Ordering::SeqCst), 1);
}

#[test]
fn placement_intersects_controller_housekeeping_and_online_admission() {
    let ops = MockOps::with_cpus(4);
    let housekeeping = CpuMask::try_from_cpus([CpuId(1), CpuId(2), CpuId(3)]).unwrap();
    let registry = Registry::with_housekeeping(ops.clone(), housekeeping, CpuId(2)).unwrap();
    let request = |policy| IrqRequest::new(|_| IrqReturn::Handled).placement(policy);
    let preferred = IrqPlacement::Prefer(CpuId(2));
    let line = irq(46);
    ops.limit_targets(line, &[0, 1]);
    for cpu in [0, 2, CpuMask::CAPACITY, usize::MAX] {
        assert_eq!(
            registry.request(line, request(IrqPlacement::Fixed(CpuId(cpu)))),
            Err(IrqError::InvalidCpu)
        );
    }
    registry.close_global_target(CpuId(1)).unwrap();
    for policy in [
        preferred,
        IrqPlacement::Fixed(CpuId(1)),
        IrqPlacement::Default,
    ] {
        assert_eq!(
            registry.request(line, request(policy)),
            Err(IrqError::CpuOffline)
        );
    }
    assert!(
        ops.calls()
            .iter()
            .all(|call| matches!(call, OpCall::Reachable(_)))
    );
    registry.reopen_global_target(CpuId(1));
    for policy in [preferred, IrqPlacement::Default] {
        let handle = registry.request(line, request(policy)).unwrap();
        assert_eq!(registry.affinity(handle), Ok(IrqAffinity::Fixed(CpuId(1))));
        assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(1)));
        assert_eq!(registry.close_global_target(CpuId(1)), Err(IrqError::Busy));
        registry.free(handle).unwrap();
    }

    ops.limit_targets(line, &[1, 2, 3]);
    for (preference, expected) in [(3, 3), (0, 2)] {
        let handle = registry
            .request(line, request(IrqPlacement::Prefer(CpuId(preference))))
            .unwrap();
        assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(expected)));
        registry.free(handle).unwrap();
    }
    ops.set_online(2, false);
    let handle = registry.request(line, request(preferred)).unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(1)));
    registry.free(handle).unwrap();
    ops.inner
        .reachable
        .lock()
        .unwrap()
        .insert(line, Err(IrqError::Unsupported));
    for policy in [preferred, IrqPlacement::Fixed(CpuId(1))] {
        assert_eq!(
            registry.request(line, request(policy)),
            Err(IrqError::Unsupported)
        );
    }
}

#[test]
fn deferred_placement_waits_only_for_a_planned_boot_target() {
    let ops = MockOps::with_cpus(3);
    let registry = Registry::new(ops.clone());
    let request = |policy| {
        IrqRequest::new(|_| IrqReturn::Handled)
            .placement(policy)
            .share_mode(ShareMode::Shared)
            .auto_enable(AutoEnable::No)
    };
    let prefer = IrqPlacement::Prefer(CpuId(0));
    for line in 47..50 {
        // A firmware-enabled line must also stay masked after publication.
        ops.set_line_enabled(line, None, line == 47);
        ops.limit_targets(irq(line), &[1, 2]);
    }
    ops.set_online(1, false);
    ops.set_online(2, false);
    assert_eq!(
        registry.request(irq(47), request(prefer)),
        Err(IrqError::CpuOffline)
    );
    registry.prepare_boot_cpus(CpuMask::first_n(3)).unwrap();
    registry.cpu_online(CpuId(0)).unwrap();
    assert_eq!(
        registry.request(irq(47), request(IrqPlacement::Fixed(CpuId(1)))),
        Err(IrqError::CpuOffline)
    );
    let pending = registry.request(irq(47), request(prefer)).unwrap();
    let fixed_peer = registry.request(irq(47), request(IrqPlacement::Fixed(CpuId(1))));
    assert_eq!(
        (registry.status(pending).unwrap().line_enabled, fixed_peer),
        (false, Err(IrqError::CpuOffline))
    );
    let disabled = registry.request(irq(48), request(prefer)).unwrap();
    let removed = registry.request(irq(49), request(prefer)).unwrap();
    for handle in [pending, disabled, removed] {
        registry.enable(handle).unwrap();
        assert_eq!(registry.affinity(handle), Ok(IrqAffinity::Fixed(CpuId(1))));
        assert!(!registry.status(handle).unwrap().line_enabled);
    }
    registry.disable(disabled).unwrap();
    registry.free(removed).unwrap();
    ops.set_online(2, true);
    registry.cpu_online(CpuId(2)).unwrap();
    assert!(
        !ops.calls()
            .iter()
            .any(|call| matches!(call, OpCall::SetEnabled { enabled: true, .. }))
    );
    ops.clear_calls();
    ops.set_online(1, true);
    registry.cpu_online(CpuId(1)).unwrap();
    assert_eq!(
        ops.calls(),
        [OpCall::SetEnabled {
            irq: 47,
            cpu: None,
            enabled: true
        }]
    );
    assert!(registry.status(pending).unwrap().line_enabled);
    assert!(!registry.status(disabled).unwrap().line_enabled);
    assert_eq!(registry.status(removed), Err(IrqError::NotFound));
}

#[test]
fn fixed_affinity_is_set_before_restoring_enabled_line() {
    let ops = MockOps::with_cpus(2);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    registry
        .request(
            irq(41),
            count_request(&counter).placement(IrqPlacement::Fixed(CpuId(1))),
        )
        .unwrap();

    assert_eq!(
        ops.calls(),
        vec![
            OpCall::Reachable(irq(41)),
            OpCall::IsEnabled { irq: 41, cpu: None },
            OpCall::SetEnabled {
                irq: 41,
                cpu: None,
                enabled: false,
            },
            OpCall::Synchronize(CpuId(0)),
            OpCall::Synchronize(CpuId(1)),
            OpCall::SetAffinity {
                irq: irq(41),
                affinity: IrqAffinity::Fixed(CpuId(1)),
            },
            OpCall::IsEnabled { irq: 41, cpu: None },
            OpCall::SetEnabled {
                irq: 41,
                cpu: None,
                enabled: true,
            },
        ]
    );
}

#[test]
fn fixed_affinity_rejects_offline_cpu_and_controller_failure() {
    let ops = MockOps::with_cpus(2);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    ops.set_online(1, false);
    assert_eq!(
        registry.request(
            irq(42),
            count_request(&counter).placement(IrqPlacement::Fixed(CpuId(1))),
        ),
        Err(IrqError::CpuOffline)
    );

    ops.set_online(1, true);
    ops.clear_calls();
    ops.fail(
        OpCall::IsEnabled { irq: 42, cpu: None },
        IrqError::Unsupported,
    );
    assert_eq!(
        registry.request(
            irq(42),
            count_request(&counter).placement(IrqPlacement::Fixed(CpuId(1)))
        ),
        Err(IrqError::Unsupported)
    );
    assert!(
        ops.calls()
            .iter()
            .all(|call| matches!(call, OpCall::Reachable(_) | OpCall::IsEnabled { .. }))
    );
    ops.fail(
        OpCall::SetAffinity {
            irq: irq(42),
            affinity: IrqAffinity::Fixed(CpuId(1)),
        },
        IrqError::Controller,
    );
    assert_eq!(
        registry.request(
            irq(42),
            count_request(&counter).placement(IrqPlacement::Fixed(CpuId(1))),
        ),
        Err(IrqError::Controller)
    );
}

#[test]
fn shared_requests_preserve_the_effective_target_or_fail_without_writes() {
    let ops = MockOps::with_cpus(2);
    let registry = Registry::new(ops.clone());
    let fixed = IrqPlacement::Fixed(CpuId(0));
    let shared = |placement| {
        IrqRequest::new(|_| IrqReturn::Handled)
            .share_mode(ShareMode::Shared)
            .placement(placement)
    };
    let owner = registry.request(irq(43), shared(fixed)).unwrap();
    ops.clear_calls();
    for policy in [fixed, IrqPlacement::Default, IrqPlacement::Prefer(CpuId(1))] {
        registry.request(irq(43), shared(policy)).unwrap();
    }
    assert_eq!(
        registry.request(irq(43), shared(IrqPlacement::Fixed(CpuId(1)))),
        Err(IrqError::Busy)
    );
    assert_eq!(
        registry.request(irq(43), shared(fixed).hard_handler()),
        Err(IrqError::Busy)
    );
    assert_eq!(registry.affinity(owner), Ok(IrqAffinity::Fixed(CpuId(0))));
    assert!(ops.calls().is_empty(), "{:?}", ops.calls());
    let source = irq(51);
    let first = registry.request(source, shared(fixed)).unwrap();
    registry.free(first).unwrap();
    let next = registry
        .request(source, shared(IrqPlacement::Default))
        .unwrap();
    assert_eq!(registry.affinity(next), Ok(ops.target(source)));
    assert_eq!(ops.target(source), IrqAffinity::Any);

    let outcome = registry.dispatch(irq(43), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert_eq!(outcome.called, 4);

    registry
        .request(irq(45), shared(IrqPlacement::Default))
        .unwrap();
    ops.clear_calls();
    registry
        .request(irq(45), shared(IrqPlacement::Default))
        .unwrap();
    for policy in [fixed, IrqPlacement::Prefer(CpuId(0))] {
        assert_eq!(
            registry.request(irq(45), shared(policy)),
            Err(IrqError::Busy)
        );
    }
    assert!(ops.calls().is_empty(), "{:?}", ops.calls());
}
