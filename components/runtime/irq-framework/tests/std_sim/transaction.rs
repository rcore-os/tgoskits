use super::*;

#[test]
fn failed_unmask_rolls_back_the_route_and_drops_the_new_action() {
    let ops = MockOps::with_cpus(3);
    let registry = Arc::new(Registry::new(ops.clone()));
    let line = irq(36);
    let before = IrqAffinity::Fixed(CpuId(2));
    ops.inner.targets.lock().unwrap().insert(line, before);
    ops.fail_set_enabled(36, None, true);
    let token = Arc::new(());
    let owned = token.clone();
    let (entered, observed) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let request = IrqRequest::new(move |_| {
        let _owner = &owned;
        entered.send(()).unwrap();
        release.recv().unwrap();
        IrqReturn::Handled
    })
    .placement(IrqPlacement::Fixed(CpuId(1)));
    let unmask = ops.pause_at(OpCall::SetEnabled {
        irq: 36,
        cpu: None,
        enabled: true,
    });
    let registering = registry.clone();
    let registration = thread::spawn(move || registering.request(line, request));
    unmask.wait();
    let delivering = registry.clone();
    let dispatch = thread::spawn(move || delivering.dispatch(line, CpuId(1), IrqOrigin::Kernel));
    observed.recv_timeout(Duration::from_secs(5)).unwrap();
    let drain = ops.pause_at(OpCall::WaitForDispatch);
    unmask.resume();
    drain.wait();
    let during = (
        ops.enabled(line, None),
        ops.target(line),
        Arc::strong_count(&token),
    );
    resume.send(()).unwrap();
    let outcome = dispatch.join().unwrap();
    drain.resume();
    assert_eq!(registration.join().unwrap(), Err(IrqError::Controller));
    assert_eq!(during, (false, IrqAffinity::Fixed(CpuId(1)), 2));
    assert_eq!(outcome.called, 1);
    assert_eq!(ops.target(line), before);
    assert!(ops.enabled(line, None));
    assert_eq!(
        registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
        0
    );
    assert_eq!(Arc::strong_count(&token), 1);
    registry.close_global_target(CpuId(1)).unwrap();
}

#[test]
fn registration_pins_its_target_before_the_first_controller_write() {
    let ops = MockOps::with_cpus(3);
    let registry = Arc::new(Registry::new(ops.clone()));
    ops.inner
        .targets
        .lock()
        .unwrap()
        .insert(irq(52), IrqAffinity::Fixed(CpuId(0)));
    let pause = ops.pause_at(OpCall::IsEnabled { irq: 52, cpu: None });
    let registering = registry.clone();
    let request =
        || IrqRequest::new(|_| IrqReturn::Handled).placement(IrqPlacement::Fixed(CpuId(1)));
    let registration = thread::spawn(move || registering.request(irq(52), request()));
    pause.wait();
    let previous = registry.close_global_target(CpuId(0));
    let offline = registry.close_global_target(CpuId(1));
    let conflict = registry.request(irq(52), request());
    let other = registry.request(irq(53), IrqRequest::new(|_| IrqReturn::Handled));
    pause.resume();
    let result = registration.join().unwrap();
    assert_eq!(previous, Err(IrqError::Busy));
    assert_eq!(offline, Err(IrqError::Busy));
    assert_eq!(conflict, Err(IrqError::Busy));
    registry.free(other.unwrap()).unwrap();
    registry.free(result.unwrap()).unwrap();
    registry.close_global_target(CpuId(1)).unwrap();
}

#[test]
fn migration_drains_the_old_generation_and_reserves_both_targets() {
    let ops = MockOps::with_cpus(3);
    let registry = Arc::new(Registry::new(ops.clone()));
    let line = irq(55);
    let call = || IrqRequest::new(|_| IrqReturn::Handled).share_mode(ShareMode::Shared);
    let owner = registry
        .request(line, call().placement(IrqPlacement::Prefer(CpuId(0))))
        .unwrap();
    ops.set_current_cpu(2);
    let rendezvous = OpCall::Synchronize(CpuId(0));
    ops.fail(rendezvous, IrqError::Timeout);
    assert_eq!(
        registry.set_affinity(owner, IrqPlacement::Fixed(CpuId(1))),
        Err(IrqError::Timeout),
        "migration must not pass a CPU that can still own the old claim"
    );
    assert!(ops.enabled(line, None));
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(0)));
    assert_eq!(registry.affinity(owner), Ok(ops.target(line)));

    let activation = DeferredActivation::Message;
    assert!(matches!(
        registry.publish_threaded(line, CpuId(0), activation),
        Ok(ThreadedRoute::Queued(CpuId(0)))
    ));
    // CPU 0 has already read the controller claim, but has not yet
    // entered the registry. It must still see the old dispatch generation.
    let entry = ops.pause_at(rendezvous);
    let moving = registry.clone();
    let migration =
        thread::spawn(move || moving.set_affinity(owner, IrqPlacement::Fixed(CpuId(1))));
    entry.wait();
    let entry_masked = !ops.enabled(line, None);
    let entry_target = ops.target(line);
    let acknowledged = registry.dispatch(line, CpuId(0), IrqOrigin::Kernel);
    let wait = ops.pause_at(OpCall::WaitForDispatch);
    entry.resume();
    wait.wait();
    ops.set_current_cpu(0);
    let conflicts = [
        registry.request(line, call()).map(|_| ()),
        registry.enable(owner),
        registry.disable(owner),
        registry.free(owner),
        registry.set_affinity(owner, IrqPlacement::Default),
        registry.close_global_target(CpuId(0)),
        registry.close_global_target(CpuId(1)),
    ];
    let masked = !ops.enabled(line, None);
    let old_target = ops.target(line);
    let rejected = matches!(
        registry.publish_threaded(line, CpuId(0), activation),
        Ok(ThreadedRoute::Unclaimed)
    );
    let direct = registry.dispatch(line, CpuId(0), IrqOrigin::Kernel);
    let (old, _) = registry.take_threaded(CpuId(0)).unwrap();
    let completion = old.run(|| Ok::<(), ()>(())).ok();
    wait.resume();
    migration.join().unwrap().unwrap();
    assert!(entry_masked);
    assert_eq!(entry_target, IrqAffinity::Fixed(CpuId(0)));
    assert_eq!(acknowledged.called, 1);
    assert_eq!(conflicts, [Err(IrqError::Busy); 7]);
    assert!(masked && rejected && direct.called == 0);
    assert_eq!(old_target, IrqAffinity::Fixed(CpuId(0)));
    assert_eq!(completion.unwrap().called, 1);
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(1)));
    assert_eq!(registry.affinity(owner), Ok(ops.target(line)));
    assert!(ops.enabled(line, None));
    assert_eq!(
        registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
        0
    );
    assert_eq!(
        registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
        1
    );
    // A separate disable can mask the line while an acknowledged old
    // interrupt is still entering. A masked migration must drain it too.
    registry.disable(owner).unwrap();
    ops.fail(OpCall::Synchronize(CpuId(1)), IrqError::Timeout);
    assert_eq!(
        registry.set_affinity(owner, IrqPlacement::Fixed(CpuId(2))),
        Err(IrqError::Timeout)
    );
    assert_eq!(registry.affinity(owner), Ok(IrqAffinity::Fixed(CpuId(1))));
    assert!(!ops.enabled(line, None));
    registry
        .set_affinity(owner, IrqPlacement::Fixed(CpuId(2)))
        .unwrap();
    assert!(!ops.enabled(line, None));
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(2)));
    registry.close_global_target(CpuId(0)).unwrap();
    registry.close_global_target(CpuId(1)).unwrap();
    registry.free(owner).unwrap();
    assert_eq!(
        registry.set_affinity(owner, IrqPlacement::Default),
        Err(IrqError::NotFound)
    );
    registry.close_global_target(CpuId(2)).unwrap();
}

#[test]
fn failed_migration_reactivates_the_pending_target_that_came_online_during_resume() {
    let ops = MockOps::with_cpus(3);
    let registry = Arc::new(Registry::new(ops.clone()));
    let line = irq(54);
    ops.set_line_enabled(54, None, false);
    ops.limit_targets(line, &[1, 2]);
    ops.set_online(1, false);
    ops.set_online(2, false);
    registry.prepare_boot_cpus(CpuMask::first_n(3)).unwrap();
    registry.cpu_online(CpuId(0)).unwrap();
    let owner = registry
        .request(
            line,
            IrqRequest::new(|_| IrqReturn::Handled)
                .placement(IrqPlacement::Prefer(CpuId(0)))
                .auto_enable(AutoEnable::No),
        )
        .unwrap();
    registry.enable(owner).unwrap();
    ops.set_online(2, true);
    registry.cpu_online(CpuId(2)).unwrap();
    let pause = ops.pause_at(OpCall::SetEnabled {
        irq: 54,
        cpu: None,
        enabled: true,
    });
    ops.fail_set_enabled(54, None, true);
    let moving = registry.clone();
    let migration =
        thread::spawn(move || moving.set_affinity(owner, IrqPlacement::Fixed(CpuId(2))));
    pause.wait();
    ops.set_online(1, true);
    let online = registry.cpu_online(CpuId(1));
    pause.resume();
    assert_eq!(migration.join().unwrap(), Err(IrqError::Controller));
    online.unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(1)));
    assert!(ops.enabled(line, None));
    assert!(registry.status(owner).unwrap().line_enabled);
    registry.free(owner).unwrap();
}

#[test]
fn migration_replaces_only_the_callers_policy_and_rolls_back_on_failure() {
    let ops = MockOps::with_cpus(3);
    let registry = Registry::new(ops.clone());
    let line = irq(56);
    let fixed = |n| IrqPlacement::Fixed(CpuId(n));
    let shared = |placement| {
        IrqRequest::new(|_| IrqReturn::Handled)
            .share_mode(ShareMode::Shared)
            .placement(placement)
    };
    let owner = registry
        .request(line, shared(IrqPlacement::Default))
        .unwrap();
    registry.set_affinity(owner, fixed(0)).unwrap();
    let other = registry.request(line, shared(fixed(0))).unwrap();
    ops.clear_calls();
    assert_eq!(registry.set_affinity(owner, fixed(1)), Err(IrqError::Busy));
    assert!(ops.calls().is_empty());
    registry
        .set_affinity(owner, IrqPlacement::Prefer(CpuId(2)))
        .unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(0)));
    registry.set_affinity(other, fixed(1)).unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(1)));
    ops.fail_set_enabled(56, None, true);
    assert_eq!(
        registry.set_affinity(other, fixed(2)),
        Err(IrqError::Controller)
    );
    assert!(ops.enabled(line, None));
    assert_eq!(registry.affinity(owner), Ok(IrqAffinity::Fixed(CpuId(1))));
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(1)));
    assert_eq!(registry.set_affinity(owner, fixed(2)), Err(IrqError::Busy));
    assert_eq!(
        registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
        2
    );
    registry.close_global_target(CpuId(2)).unwrap();
    registry.reopen_global_target(CpuId(2));
    registry.set_affinity(other, IrqPlacement::Default).unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Fixed(CpuId(2)));
    registry.set_affinity(owner, IrqPlacement::Default).unwrap();
    assert_eq!(ops.target(line), IrqAffinity::Any);
    assert_eq!(registry.affinity(other), Ok(IrqAffinity::Any));
}

#[test]
fn failed_mask_keeps_the_callback_owned_until_recovery_can_drain_it() {
    let ops = MockOps::with_cpus(2);
    let registry = Arc::new(Registry::new(ops.clone()));
    let line = irq(57);
    ops.set_line_enabled(57, None, false);
    ops.fail_set_enabled(57, None, true);
    ops.fail(
        OpCall::SetEnabled {
            irq: 57,
            cpu: None,
            enabled: false,
        },
        IrqError::Timeout,
    );
    let token = Arc::new(());
    let owned = token.clone();
    let request = IrqRequest::new(move |_| {
        let _owner = &owned;
        IrqReturn::Handled
    })
    .placement(IrqPlacement::Fixed(CpuId(1)));
    let pause = ops.pause_at(OpCall::SetEnabled {
        irq: 57,
        cpu: None,
        enabled: true,
    });
    let registering = registry.clone();
    let registration = thread::spawn(move || registering.request(line, request));
    pause.wait();
    let delivery = registry.publish_threaded(line, CpuId(1), DeferredActivation::Message);
    pause.resume();
    assert_eq!(registration.join().unwrap(), Err(IrqError::Quarantined));
    assert!(matches!(delivery, Ok(ThreadedRoute::Queued(CpuId(1)))));
    ops.set_current_cpu(1);
    let (queued, _) = registry.take_threaded(CpuId(1)).unwrap();
    assert_eq!(queued.run(|| Ok::<(), ()>(())).ok().unwrap().called, 0);
    let fault = registry.fault(line).unwrap();
    assert_eq!(fault.cause, IrqError::Controller);
    assert_eq!(fault.recovery, IrqError::Timeout);
    assert_eq!(fault.mask_error, Some(IrqError::Timeout));
    assert_eq!(registry.close_global_target(CpuId(1)), Err(IrqError::Busy));
    assert_eq!(Arc::strong_count(&token), 2);
    assert!(ops.enabled(line, None));
    assert_eq!(
        registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
        0
    );
    assert_eq!(
        registry.request(line, IrqRequest::new(|_| IrqReturn::Handled)),
        Err(IrqError::Quarantined)
    );

    ops.fail(OpCall::Synchronize(CpuId(1)), IrqError::Timeout);
    assert_eq!(registry.retry_recovery(line), Err(IrqError::Quarantined));
    assert!(!ops.enabled(line, None));
    assert_eq!(Arc::strong_count(&token), 2);
    assert_eq!(
        registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
        0
    );
    assert_eq!(
        registry.request(line, IrqRequest::new(|_| IrqReturn::Handled)),
        Err(IrqError::Quarantined)
    );
    assert_eq!(registry.close_global_target(CpuId(1)), Err(IrqError::Busy));

    // A failure after the entry and dispatch drains must retain the rollback, not
    // attempt a second detach of an already retired action on retry.
    ops.fail(
        OpCall::SetAffinity {
            irq: line,
            affinity: IrqAffinity::Any,
        },
        IrqError::Busy,
    );
    assert_eq!(registry.retry_recovery(line), Err(IrqError::Quarantined));
    let fault = registry.fault(line).unwrap();
    assert_eq!(fault.cause, IrqError::Controller);
    assert_eq!(fault.recovery, IrqError::Busy);
    assert!(fault.mask_error.is_none());
    assert!(!ops.enabled(line, None));
    assert_eq!(Arc::strong_count(&token), 1);
    registry.retry_recovery(line).unwrap();
    assert!(registry.fault(line).is_none());
    assert_eq!(ops.target(line), IrqAffinity::Any);
    assert!(!ops.enabled(line, None));
    registry.close_global_target(CpuId(1)).unwrap();
    let live = registry
        .request(line, IrqRequest::new(|_| IrqReturn::Handled))
        .unwrap();
    assert_eq!(
        registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
        1
    );
    registry.free(live).unwrap();
}

#[test]
fn migration_quarantines_a_failed_restore_and_retries_without_losing_the_owner() {
    let ops = MockOps::with_cpus(2);
    let registry = Registry::new(ops.clone());
    let line = irq(58);
    let original = IrqAffinity::Fixed(CpuId(0));
    let handle = registry
        .request(
            line,
            IrqRequest::new(|_| IrqReturn::Handled).placement(IrqPlacement::Fixed(CpuId(0))),
        )
        .unwrap();
    ops.fail_set_enabled(58, None, true);
    ops.fail_set_enabled(58, None, false);
    let sync = OpCall::Synchronize(CpuId(1));
    ops.fail(sync, IrqError::Timeout);
    ops.fail(sync, IrqError::Timeout);
    ops.fail(
        OpCall::SetAffinity {
            irq: line,
            affinity: original,
        },
        IrqError::Timeout,
    );
    assert_eq!(
        registry.set_affinity(handle, IrqPlacement::Fixed(CpuId(1))),
        Err(IrqError::Quarantined)
    );
    assert_eq!(
        registry.fault(line).unwrap().mask_error,
        Some(IrqError::Controller)
    );
    for cpu in [CpuId(0), CpuId(1)] {
        assert_eq!(registry.close_global_target(cpu), Err(IrqError::Busy));
    }
    assert_eq!(registry.retry_recovery(line), Err(IrqError::Quarantined));
    let fault = registry.fault(line).unwrap();
    assert_eq!(fault.cause, IrqError::Controller);
    assert_eq!(fault.recovery, IrqError::Timeout);
    assert!(fault.mask_error.is_none());
    assert_eq!(registry.enable(handle), Err(IrqError::Quarantined));
    assert_eq!(
        registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
        1
    );
    assert_eq!(
        registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
        0
    );
    thread::scope(|scope| {
        let entry = ops.pause_at(sync);
        let retry = scope.spawn(|| registry.retry_recovery(line));
        entry.wait();
        for cpu in [CpuId(0), CpuId(1)] {
            assert_eq!(registry.close_global_target(cpu), Err(IrqError::Busy));
        }
        assert_eq!(
            registry.dispatch(line, CpuId(1), IrqOrigin::Kernel).called,
            1
        );
        entry.resume();
        assert_eq!(retry.join().unwrap(), Err(IrqError::Quarantined));
    });
    assert_eq!(registry.retry_recovery(line), Err(IrqError::Quarantined));
    assert!(!ops.enabled(line, None));
    assert_eq!(registry.close_global_target(CpuId(0)), Err(IrqError::Busy));
    // Only the failed route write remains after both drains have finished.
    registry.close_global_target(CpuId(1)).unwrap();
    assert_eq!(registry.enable(handle), Err(IrqError::Quarantined));
    assert_eq!(
        registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
        0
    );
    ops.fail_set_enabled(58, None, true);
    ops.fail(OpCall::Synchronize(CpuId(0)), IrqError::Timeout);
    assert_eq!(registry.retry_recovery(line), Err(IrqError::Quarantined));
    assert!(!ops.enabled(line, None));
    assert_eq!(ops.target(line), original);
    assert_eq!(
        registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
        1
    );
    registry.retry_recovery(line).unwrap();
    assert_eq!(registry.affinity(handle), Ok(original));
    assert_eq!(ops.target(line), original);
    assert!(ops.enabled(line, None));
    assert_eq!(
        registry.dispatch(line, CpuId(0), IrqOrigin::Kernel).called,
        1
    );
    registry.free(handle).unwrap();
}

#[test]
fn stale_disable_does_not_override_concurrent_enable() {
    let ops = MockOps::with_cpus(1);
    let registry = Arc::new(Registry::new(ops.clone()));
    let shared = || IrqRequest::new(|_| IrqReturn::Handled).share_mode(ShareMode::Shared);
    let first = registry.request(irq(21), shared()).unwrap();
    let second = registry
        .request(irq(21), shared().auto_enable(AutoEnable::No))
        .unwrap();
    let pause = ops.pause_at(OpCall::SetEnabled {
        irq: 21,
        cpu: None,
        enabled: false,
    });
    let disabling = registry.clone();
    let disable_thread = thread::spawn(move || disabling.disable(first));
    pause.wait();
    let conflict = registry.enable(second);
    pause.resume();
    disable_thread.join().unwrap().unwrap();
    assert_eq!(conflict, Err(IrqError::Busy));
    assert!(!ops.enabled(irq(21), None));
    registry.enable(second).unwrap();
    assert!(ops.enabled(irq(21), None));
}

#[test]
fn exclusive_reservation_pins_both_targets_and_never_programs_hardware() {
    let ops = MockOps::with_cpus(3);
    let registry = Registry::new(ops.clone());
    let id = irq(47);
    let host = || registry.request(id, IrqRequest::new(|_| IrqReturn::Handled));
    let acquire = || registry.reserve_global(id, CpuId(1));
    let old = IrqAffinity::Fixed(CpuId(2));
    ops.set_affinity(id, old).unwrap();
    // The saved target may no longer appear in the reachable set.
    ops.limit_targets(id, &[0, 1]);
    ops.clear_calls();
    assert!(matches!(acquire(), Err(IrqError::Busy)));
    assert!(ops.enabled(id, None));
    ops.set_line_enabled(47, None, false);
    let reservation = acquire().unwrap();
    assert!(ops.calls().contains(&OpCall::Synchronize(CpuId(2))));
    assert!(matches!(acquire(), Err(IrqError::Busy)));
    assert_eq!(host(), Err(IrqError::Busy));
    for cpu in [CpuId(1), CpuId(2)] {
        assert_eq!(registry.close_global_target(cpu), Err(IrqError::Busy));
    }
    registry.close_global_target(CpuId(0)).unwrap();
    registry.reopen_global_target(CpuId(0));
    ops.fail(OpCall::Synchronize(CpuId(1)), IrqError::Timeout);
    assert_eq!(reservation.synchronize_entry(), Err(IrqError::Timeout));
    assert_eq!(host(), Err(IrqError::Busy));
    reservation.synchronize_entry().unwrap();
    reservation.release();
    assert_eq!(ops.target(id), old);
    assert!(!ops.enabled(id, None));
    assert_no_writes(&ops);
    registry.close_global_target(CpuId(1)).unwrap();
    registry.reopen_global_target(CpuId(1));

    let handle = host().unwrap();
    registry.disable(handle).unwrap();
    assert!(matches!(acquire(), Err(IrqError::Busy)));
    registry.free(handle).unwrap();
    ops.clear_calls();
    acquire().unwrap().release();
    assert_no_writes(&ops);
    registry.free(host().unwrap()).unwrap();
}

fn assert_no_writes(ops: &MockOps) {
    assert!(
        !ops.calls()
            .iter()
            .any(|call| matches!(call, OpCall::SetAffinity { .. } | OpCall::SetEnabled { .. }))
    );
}

#[test]
fn reservation_drains_prior_receivers_even_outside_housekeeping() {
    let ops = MockOps::with_cpus(3);
    let id = irq(48);
    ops.set_line_enabled(48, None, false);
    let allowed = CpuMask::first_n(2);
    let registry = Registry::with_housekeeping(ops.clone(), allowed, CpuId(0)).unwrap();
    let sync = OpCall::Synchronize(CpuId(2));
    ops.fail(sync, IrqError::Timeout);
    assert!(matches!(
        registry.reserve_global(id, CpuId(1)),
        Err(IrqError::Timeout)
    ));
    thread::scope(|scope| {
        let paused = ops.pause_at(sync);
        let handoff = scope.spawn(|| registry.reserve_global(id, CpuId(1)).unwrap());
        paused.wait();
        let conflict = registry.request(id, IrqRequest::new(|_| IrqReturn::Handled));
        let closing = registry.close_global_target(CpuId(1));
        let old = registry.close_global_target(CpuId(2));
        paused.resume();
        let reservation = handoff.join().unwrap();
        assert_eq!(conflict, Err(IrqError::Busy));
        assert_eq!(closing, Err(IrqError::Busy));
        assert_eq!(old, Err(IrqError::Busy));
        registry.close_global_target(CpuId(2)).unwrap();
        reservation.release();
    });
    assert_no_writes(&ops);
    registry.close_global_target(CpuId(1)).unwrap();
}
