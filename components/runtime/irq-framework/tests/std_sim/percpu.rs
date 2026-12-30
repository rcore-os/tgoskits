use super::*;

#[test]
fn failed_percpu_snapshot_restores_already_disabled_cpu_lines() {
    let ops = MockOps::with_cpus(2);
    ops.fail_set_enabled(37, Some(1), false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));
    let mut cpus = CpuMask::empty();
    cpus.insert(CpuId(0));
    cpus.insert(CpuId(1));

    let err = registry
        .request(
            irq(37),
            count_request(&counter).scope(IrqScope::PerCpu { cpus }),
        )
        .unwrap_err();

    assert_eq!(err, IrqError::Quarantined);
    let fault = registry.fault(irq(37)).unwrap();
    assert_eq!(fault.cause, IrqError::Controller);
    assert_eq!(fault.mask_error, Some(IrqError::Controller));
    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled {
                irq: 37,
                cpu: Some(0),
            },
            OpCall::SetEnabled {
                irq: 37,
                cpu: Some(0),
                enabled: false,
            },
            OpCall::IsEnabled {
                irq: 37,
                cpu: Some(1),
            },
            OpCall::SetEnabled {
                irq: 37,
                cpu: Some(1),
                enabled: false,
            },
            OpCall::SetEnabled {
                irq: 37,
                cpu: Some(0),
                enabled: true,
            },
        ]
    );
    assert!(ops.enabled(irq(37), Some(0)));
    registry.retry_recovery(irq(37)).unwrap();
    assert!(ops.enabled(irq(37), Some(1)));
    assert!(registry.fault(irq(37)).is_none());
    assert_eq!(
        registry
            .dispatch(irq(37), CpuId(0), IrqOrigin::Kernel)
            .called,
        0
    );
    assert_eq!(
        registry
            .dispatch(irq(37), CpuId(1), IrqOrigin::Kernel)
            .called,
        0
    );
}

#[test]
fn percpu_request_temporarily_disables_and_restores_online_target_cpu_line() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    registry
        .request(
            irq(35),
            count_request(&counter)
                .scope(IrqScope::PerCpu {
                    cpus: CpuMask::from_cpu(CpuId(2)),
                })
                .auto_enable(AutoEnable::No),
        )
        .unwrap();

    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled {
                irq: 35,
                cpu: Some(2),
            },
            OpCall::SetEnabled {
                irq: 35,
                cpu: Some(2),
                enabled: false,
            },
            OpCall::SetEnabled {
                irq: 35,
                cpu: Some(2),
                enabled: true,
            },
        ]
    );
    assert_eq!(ops.inner.remote_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        registry
            .dispatch(irq(35), CpuId(2), IrqOrigin::Kernel)
            .called,
        0
    );
}

#[test]
fn per_cpu_action_dispatches_only_on_matching_cpu() {
    let ops = MockOps::with_cpus(3);
    let registry = Registry::new(ops.clone());
    let line = irq(9);
    let calls = [AtomicUsize::new(0), AtomicUsize::new(0)].map(Arc::new);
    let handles = [0, 1].map(|cpu| {
        registry
            .request(
                line,
                shared_local(&calls[cpu], CpuMask::from_cpu(CpuId(cpu))),
            )
            .unwrap()
    });
    let dispatch = |cpu| {
        registry
            .dispatch(line, CpuId(cpu), IrqOrigin::Kernel)
            .called
    };
    assert_eq!(dispatch(0), 1);
    assert_eq!(calls.each_ref().map(|c| c.load(Ordering::SeqCst)), [1, 0]);
    assert_eq!((dispatch(1), dispatch(2)), (1, 0));
    assert_eq!(calls.each_ref().map(|c| c.load(Ordering::SeqCst)), [1, 1]);

    // Neither occurrence may be counted against a different CPU's action.
    let messages =
        [0, 1].map(|cpu| registry.publish_threaded(line, CpuId(cpu), DeferredActivation::Message));
    for message in messages {
        assert!(matches!(message, Err(IrqError::Unsupported)));
    }
    for (cpu, handle) in handles.into_iter().enumerate() {
        ops.set_current_cpu(cpu);
        assert!(registry.take_threaded(CpuId(cpu)).is_none());
        assert_eq!(registry.status(handle).unwrap().in_flight, 0);
    }
    assert_eq!((dispatch(0), dispatch(1)), (1, 1));
    assert_eq!(calls.each_ref().map(|c| c.load(Ordering::SeqCst)), [2, 2]);
}

#[test]
fn per_cpu_concurrent_action_allows_parallel_dispatch_on_different_cpus() {
    let registry = Arc::new(Registry::new(MockOps::with_cpus(4)));
    let (entered, arrivals) = mpsc::channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let mut cpus = CpuMask::empty();
    cpus.insert(CpuId(1));
    cpus.insert(CpuId(2));

    registry
        .request(
            irq(49),
            IrqRequest::new_concurrent(move |ctx| {
                count.fetch_add(1, Ordering::SeqCst);
                let (hold, release) = mpsc::channel::<()>();
                if entered.send((ctx.cpu, hold)).is_ok() {
                    // Only the controller owns the token. Dropping it or
                    // abandoning the arrival queue also cancels the wait.
                    let _ = release.recv();
                }
                IrqReturn::Handled
            })
            .scope(IrqScope::PerCpu { cpus }),
        )
        .unwrap();

    let dispatch_registry = registry.clone();
    let first =
        thread::spawn(move || dispatch_registry.dispatch(irq(49), CpuId(1), IrqOrigin::Kernel));
    let first_entry = arrivals.recv_timeout(Duration::from_secs(5));

    let dispatch_registry = registry.clone();
    let second =
        thread::spawn(move || dispatch_registry.dispatch(irq(49), CpuId(2), IrqOrigin::Kernel));
    let second_entry = arrivals.recv_timeout(Duration::from_secs(5));
    // Both entries must precede either release. Reap both dispatches even
    // when the overlap failed or a worker arrived after the watchdog.
    drop(arrivals);
    let first_cpu = first_entry.map(|(cpu, _)| cpu);
    let second_cpu = second_entry.map(|(cpu, _)| cpu);
    let (first, second) = (first.join(), second.join());
    assert_eq!(first_cpu, Ok(CpuId(1)));
    assert_eq!(second_cpu, Ok(CpuId(2)));
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(first.called, 1);
    assert_eq!(second.called, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn remote_per_cpu_enable_uses_run_on_cpu_sync() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    ops.set_line_enabled(12, Some(2), false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(
            irq(12),
            count_request(&counter)
                .scope(IrqScope::PerCpu {
                    cpus: CpuMask::from_cpu(CpuId(2)),
                })
                .auto_enable(AutoEnable::No),
        )
        .unwrap();
    ops.inner.remote_calls.store(0, Ordering::SeqCst);
    ops.clear_calls();

    registry.enable(handle).unwrap();

    assert_eq!(ops.inner.remote_calls.load(Ordering::SeqCst), 1);
    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 12,
        cpu: Some(2),
        enabled: true,
    }));
}

#[test]
fn remote_per_cpu_enable_from_irq_context_is_rejected_without_ipi() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    ops.set_line_enabled(13, Some(2), false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(
            irq(13),
            count_request(&counter)
                .scope(IrqScope::PerCpu {
                    cpus: CpuMask::from_cpu(CpuId(2)),
                })
                .auto_enable(AutoEnable::No),
        )
        .unwrap();
    ops.inner.remote_calls.store(0, Ordering::SeqCst);
    ops.clear_calls();

    ops.set_in_irq(true);
    assert_eq!(registry.enable(handle), Err(IrqError::InIrqContext));
    ops.set_in_irq(false);

    assert_eq!(ops.inner.remote_calls.load(Ordering::SeqCst), 0);
    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 13,
        cpu: Some(2),
        enabled: true,
    }));
}

#[test]
fn failed_per_cpu_enable_rolls_back_action_state() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    ops.set_line_enabled(18, Some(2), false);
    ops.fail_set_enabled(18, Some(2), true);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(
            irq(18),
            count_request(&counter)
                .scope(IrqScope::PerCpu {
                    cpus: CpuMask::from_cpu(CpuId(2)),
                })
                .auto_enable(AutoEnable::No),
        )
        .unwrap();

    assert_eq!(registry.enable(handle), Err(IrqError::Controller));
    assert_eq!(
        registry
            .dispatch(irq(18), CpuId(2), IrqOrigin::Kernel)
            .called,
        0
    );
    ops.set_unsupported_status(true);
    let status = registry.status(handle).unwrap();
    assert!(!status.action_enabled);
    assert!(!status.line_enabled);
}

#[test]
fn offline_cpu_enable_is_applied_when_cpu_comes_online() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    ops.set_online(3, false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(
            irq(13),
            count_request(&counter)
                .scope(IrqScope::PerCpu {
                    cpus: CpuMask::from_cpu(CpuId(3)),
                })
                .auto_enable(AutoEnable::No),
        )
        .unwrap();

    registry.enable(handle).unwrap();
    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 13,
        cpu: Some(3),
        enabled: true,
    }));

    ops.set_online(3, true);
    registry.cpu_online(CpuId(3)).unwrap();

    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 13,
        cpu: Some(3),
        enabled: true,
    }));
}

#[test]
fn pending_enable_is_tracked_per_cpu() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    ops.set_online(2, false);
    ops.set_online(3, false);
    ops.set_line_enabled(19, Some(2), false);
    ops.set_line_enabled(19, Some(3), false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));
    let mut cpus = CpuMask::empty();
    cpus.insert(CpuId(2));
    cpus.insert(CpuId(3));

    let handle = registry
        .request(
            irq(19),
            shared_local(&counter, cpus).auto_enable(AutoEnable::No),
        )
        .unwrap();

    registry.enable(handle).unwrap();
    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 19,
        cpu: Some(2),
        enabled: true,
    }));
    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 19,
        cpu: Some(3),
        enabled: true,
    }));

    ops.set_online(2, true);
    // The CPU has reported online, but activation still belongs to its
    // online hook. Sharing unchanged demand must not activate it early.
    ops.clear_calls();
    registry
        .request(irq(19), shared_local(&counter, cpus))
        .unwrap();
    assert!(ops.calls().is_empty());
    assert!(!ops.enabled(irq(19), Some(2)));
    registry.cpu_online(CpuId(2)).unwrap();
    assert!(ops.enabled(irq(19), Some(2)));
    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 19,
        cpu: Some(2),
        enabled: true,
    }));
    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 19,
        cpu: Some(3),
        enabled: true,
    }));

    ops.set_online(3, true);
    registry.cpu_online(CpuId(3)).unwrap();
    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 19,
        cpu: Some(3),
        enabled: true,
    }));
}

#[test]
fn freeing_per_cpu_action_disables_target_cpu_line() {
    let ops = MockOps::with_cpus(2);
    ops.set_current_cpu(0);
    ops.set_line_enabled(17, Some(0), false);
    ops.set_line_enabled(17, Some(1), false);
    let registry = Registry::new(ops.clone());
    let counter = Arc::new(AtomicUsize::new(0));

    let handle = registry
        .request(
            irq(17),
            count_request(&counter)
                .scope(IrqScope::PerCpu {
                    cpus: CpuMask::from_cpu(CpuId(0)),
                })
                .auto_enable(AutoEnable::No),
        )
        .unwrap();

    ops.inner.migrate_after_lookup.store(true, Ordering::SeqCst);
    registry.enable(handle).unwrap();
    assert!(ops.enabled(irq(17), Some(0)));
    assert!(!ops.enabled(irq(17), Some(1)));
    registry.free(handle).unwrap();
    assert!(!ops.enabled(irq(17), Some(0)));

    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 17,
        cpu: Some(0),
        enabled: false,
    }));
}

fn shared_local(counter: &Arc<AtomicUsize>, cpus: CpuMask) -> IrqRequest {
    count_request(counter)
        .scope(IrqScope::PerCpu { cpus })
        .share_mode(ShareMode::Shared)
}

fn local_read(cpu: usize) -> OpCall {
    OpCall::IsEnabled {
        irq: 51,
        cpu: Some(cpu),
    }
}

fn local_write(cpu: usize, enabled: bool) -> OpCall {
    OpCall::SetEnabled {
        irq: 51,
        cpu: Some(cpu),
        enabled,
    }
}

#[test]
fn failed_local_enable_keeps_peer_live_during_mask_and_repeated_recovery() {
    let ops = MockOps::with_cpus(2);
    ops.set_line_enabled(51, Some(1), false);
    let registry = Arc::new(Registry::new(ops.clone()));
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let peer = registry
        .request(irq(51), shared_local(&a, CpuMask::first_n(1)))
        .unwrap();
    let next = registry
        .request(
            irq(51),
            shared_local(&b, CpuMask::from_cpu(CpuId(1))).auto_enable(AutoEnable::No),
        )
        .unwrap();
    ops.clear_calls();
    ops.fail_set_enabled(51, Some(1), true);
    ops.fail_set_enabled(51, Some(1), false);
    let mask = ops.pause_at(local_write(1, false));
    let worker = registry.clone();
    let enabling = thread::spawn(move || worker.enable(next));
    mask.wait();
    let dispatch = |cpu| {
        registry
            .dispatch(irq(51), CpuId(cpu), IrqOrigin::Kernel)
            .called
    };
    let during_mask = (dispatch(0), dispatch(1));
    mask.resume();
    assert_eq!(enabling.join().unwrap(), Err(IrqError::Quarantined));
    assert_eq!(during_mask, (1, 0));
    assert_eq!(registry.disable(peer), Err(IrqError::Quarantined));
    assert_eq!((dispatch(0), dispatch(0), dispatch(1)), (1, 1, 0));
    ops.fail_set_enabled(51, Some(1), false);
    assert_eq!(registry.retry_recovery(irq(51)), Err(IrqError::Quarantined));
    assert_eq!((dispatch(0), dispatch(1)), (1, 0));
    registry.retry_recovery(irq(51)).unwrap();
    assert_eq!((dispatch(0), dispatch(1)), (1, 0));
    assert_eq!(
        ops.calls(),
        [
            local_write(1, true),
            local_write(1, false),
            local_write(1, false),
            local_write(1, false)
        ]
    );
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (5, 0));
    assert!(!registry.status(next).unwrap().action_enabled);
    registry.enable(next).unwrap();
    assert_eq!(dispatch(1), 1);
    assert_eq!(b.load(Ordering::SeqCst), 1);
}

#[test]
fn failed_shared_append_preserves_overlapping_and_untouched_local_lines() {
    let ops = MockOps::with_cpus(2);
    ops.set_line_enabled(51, Some(1), false);
    let registry = Registry::new(ops.clone());
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let local = CpuMask::from_cpu(CpuId(0));
    registry.request(irq(51), shared_local(&a, local)).unwrap();
    ops.clear_calls();
    let same = registry.request(irq(51), shared_local(&b, local)).unwrap();
    assert_eq!(
        registry
            .dispatch(irq(51), CpuId(0), IrqOrigin::Kernel)
            .called,
        2
    );
    registry.free(same).unwrap();
    assert!(ops.calls().is_empty());

    ops.fail(local_read(1), IrqError::Controller);
    assert_eq!(
        registry.request(irq(51), shared_local(&b, CpuMask::first_n(2))),
        Err(IrqError::Controller)
    );
    assert_eq!(ops.calls(), [local_read(1)]);
    assert_eq!(
        registry
            .dispatch(irq(51), CpuId(1), IrqOrigin::Kernel)
            .called,
        0
    );
    ops.clear_calls();
    ops.fail_set_enabled(51, Some(1), true);
    ops.fail_set_enabled(51, Some(1), false);
    assert_eq!(
        registry.request(irq(51), shared_local(&b, CpuMask::first_n(2))),
        Err(IrqError::Quarantined)
    );
    assert_eq!(
        registry
            .dispatch(irq(51), CpuId(0), IrqOrigin::Kernel)
            .called,
        1
    );
    registry.retry_recovery(irq(51)).unwrap();
    assert_eq!(
        registry
            .dispatch(irq(51), CpuId(0), IrqOrigin::Kernel)
            .called,
        1
    );
    assert_eq!(
        registry
            .dispatch(irq(51), CpuId(1), IrqOrigin::Kernel)
            .called,
        0
    );
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (3, 1));
    assert!(ops.enabled(irq(51), Some(0)));
    assert!(!ops.enabled(irq(51), Some(1)));
    assert_eq!(
        ops.calls(),
        [
            local_read(1),
            local_write(1, true),
            local_write(1, false),
            local_write(1, false)
        ]
    );
}

#[test]
fn shared_append_recovers_only_changed_lines_across_new_cpus() {
    let ops = MockOps::with_cpus(3);
    let line = irq(51);
    ops.set_line_enabled(51, Some(1), true);
    ops.set_line_enabled(51, Some(2), false);
    let registry = Registry::new(ops.clone());
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    registry
        .request(line, shared_local(&a, CpuMask::first_n(1)))
        .unwrap();
    ops.clear_calls();
    ops.fail_set_enabled(51, Some(2), true);
    ops.fail_set_enabled(51, Some(2), false);
    assert_eq!(
        registry.request(line, shared_local(&b, CpuMask::first_n(3))),
        Err(IrqError::Quarantined)
    );
    let dispatch = |cpu| {
        registry
            .dispatch(line, CpuId(cpu), IrqOrigin::Kernel)
            .called
    };
    // CPU2's failed write already reached the controller. Its callback
    // must be suppressed even while the compensating mask is outstanding.
    assert!(ops.enabled(line, Some(2)));
    assert_eq!((dispatch(0), dispatch(1), dispatch(2)), (1, 0, 0));
    registry.retry_recovery(line).unwrap();
    assert_eq!(
        [0, 1, 2].map(|cpu| ops.enabled(line, Some(cpu))),
        [true, true, false]
    );
    assert_eq!((dispatch(0), dispatch(1), dispatch(2)), (1, 0, 0));
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (2, 0));
    assert_eq!(
        ops.calls(),
        [
            local_read(1),
            local_read(2),
            local_write(2, true),
            local_write(2, false),
            local_write(2, false)
        ]
    );
}

#[test]
fn disabled_shared_actions_keep_prearmed_lines_and_own_their_cpu_sets() {
    let ops = MockOps::with_cpus(3);
    let registry = Registry::new(ops.clone());
    let line = irq(51);
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let disabled = |cpus| shared_local(&a, cpus).auto_enable(AutoEnable::No);
    registry
        .request(line, disabled(CpuMask::first_n(1)))
        .unwrap();
    ops.clear_calls();
    registry
        .request(line, disabled(CpuMask::first_n(1)))
        .unwrap();
    assert!(ops.enabled(line, Some(0)));
    assert!(ops.calls().is_empty());
    let second = registry
        .request(line, disabled(CpuMask::from_cpu(CpuId(1))))
        .unwrap();
    assert!(ops.enabled(line, Some(1)));
    assert_eq!(ops.calls(), [local_read(1)]);
    ops.clear_calls();
    registry
        .request(line, disabled(CpuMask::first_n(2)))
        .unwrap();
    assert!(ops.calls().is_empty());
    let dispatch = |cpu| {
        registry
            .dispatch(line, CpuId(cpu), IrqOrigin::Kernel)
            .called
    };
    assert_eq!((dispatch(0), dispatch(1)), (0, 0));

    // The saved observation must survive even if readback becomes unavailable.
    ops.set_current_cpu(1);
    ops.set_unsupported_status(true);
    assert!(registry.status(second).unwrap().line_enabled);
    ops.set_line_enabled(51, Some(2), false);
    ops.clear_calls();
    registry
        .request(line, shared_local(&b, CpuMask::first_n(3)))
        .unwrap();
    assert_eq!(ops.calls(), [local_read(2), local_write(2, true)]);
    assert_eq!([0, 1, 2].map(|cpu| ops.enabled(line, Some(cpu))), [true; 3]);
    assert_eq!((dispatch(0), dispatch(1), dispatch(2)), (1, 1, 1));
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (0, 3));
}

#[test]
fn local_recovery_never_masks_a_restored_sibling_again() {
    let ops = MockOps::with_cpus(3);
    let registry = Arc::new(Registry::new(ops.clone()));
    let a = Arc::new(AtomicUsize::new(0));
    let owner = registry
        .request(irq(51), shared_local(&a, CpuMask::first_n(3)))
        .unwrap();
    let dispatch = |cpu| {
        registry
            .dispatch(irq(51), CpuId(cpu), IrqOrigin::Kernel)
            .called
    };
    ops.fail_set_enabled(51, Some(2), false);
    let restoring_peer = ops.pause_at(local_write(1, true));
    let worker = registry.clone();
    let disabling = thread::spawn(move || worker.disable(owner));
    restoring_peer.wait();
    let partial = (dispatch(0), dispatch(1), dispatch(2));
    restoring_peer.resume();
    assert_eq!(disabling.join().unwrap(), Err(IrqError::Quarantined));
    assert_eq!(partial, (1, 1, 0));
    assert_eq!((dispatch(0), dispatch(1), dispatch(2)), (1, 1, 0));
    ops.clear_calls();
    ops.fail_set_enabled(51, Some(2), true);
    let unmask = ops.pause_at(local_write(2, true));
    let worker = registry.clone();
    let restoring = thread::spawn(move || worker.retry_recovery(irq(51)));
    unmask.wait();
    let during_unmask = (dispatch(0), dispatch(1), dispatch(2));
    unmask.resume();
    assert_eq!(restoring.join().unwrap(), Err(IrqError::Quarantined));
    assert_eq!(during_unmask, (1, 1, 1));
    assert_eq!((dispatch(0), dispatch(1), dispatch(2)), (1, 1, 0));
    assert!(ops.enabled(irq(51), Some(0)) && ops.enabled(irq(51), Some(1)));
    ops.clear_calls();
    registry.retry_recovery(irq(51)).unwrap();
    assert_eq!(ops.calls(), [local_write(2, true)]);
    assert_eq!((dispatch(0), dispatch(1), dispatch(2)), (1, 1, 1));
}
