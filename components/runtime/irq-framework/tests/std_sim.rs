use std::{
    collections::BTreeMap,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use irq_framework::{
    AutoEnable, CpuId, CpuMask, HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqExecution, IrqId,
    IrqOps, IrqOrigin, IrqPlacement, IrqRequest, IrqReturn, IrqScope, Registry, ShareMode,
};

const TEST_DOMAIN: IrqDomainId = IrqDomainId(1);
const TEST_DOMAIN_A: IrqDomainId = IrqDomainId(2);
const TEST_DOMAIN_B: IrqDomainId = IrqDomainId(3);

fn domain_irq(domain: IrqDomainId, hwirq: u32) -> IrqId {
    IrqId::new(domain, HwIrq(hwirq))
}

fn raw_irq(irq: IrqId) -> usize {
    irq.hwirq.0 as usize
}

fn irq(raw: usize) -> IrqId {
    let hwirq = u32::try_from(raw).expect("test IRQ number exceeds hwirq width");
    domain_irq(TEST_DOMAIN, hwirq)
}

fn count_request(counter: &AtomicUsize) -> IrqRequest {
    let counter = counter as *const AtomicUsize as usize;
    IrqRequest::new(move |ctx| {
        assert!(ctx.irq.hwirq.0 > 0);
        let counter = unsafe { &*(counter as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::SeqCst);
        IrqReturn::Handled
    })
}

fn wake_request(counter: &AtomicUsize) -> IrqRequest {
    let counter = counter as *const AtomicUsize as usize;
    IrqRequest::new(move |_| {
        let counter = unsafe { &*(counter as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::SeqCst);
        IrqReturn::Wake
    })
}

#[derive(Clone, Default)]
struct MockOps {
    inner: Arc<MockInner>,
}

#[derive(Default)]
struct MockInner {
    current_cpu: AtomicUsize,
    in_irq: AtomicBool,
    unsupported_status: AtomicBool,
    online: Mutex<Vec<bool>>,
    reachable: Mutex<BTreeMap<IrqId, Result<CpuMask, IrqError>>>,
    targets: Mutex<BTreeMap<IrqId, IrqAffinity>>,
    line_enabled: Mutex<Vec<(usize, Option<usize>, bool)>>,
    calls: Mutex<Vec<OpCall>>,
    fail_set_enabled: Mutex<Vec<(usize, Option<usize>, bool)>>,
    fail_set_affinity: AtomicBool,
    remote_calls: AtomicUsize,
    dispatch_wait: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpCall {
    SetEnabled {
        irq: usize,
        cpu: Option<usize>,
        enabled: bool,
    },
    Reachable(IrqId),
    SetAffinity {
        irq: IrqId,
        affinity: IrqAffinity,
    },
    IsEnabled {
        irq: usize,
        cpu: Option<usize>,
    },
    IsPending {
        irq: usize,
        cpu: Option<usize>,
    },
    IsInService {
        irq: usize,
        cpu: Option<usize>,
    },
}

impl MockOps {
    fn with_cpus(count: usize) -> Self {
        Self {
            inner: Arc::new(MockInner {
                online: Mutex::new(vec![true; count]),
                ..MockInner::default()
            }),
        }
    }

    fn limit_targets(&self, irq: IrqId, targets: &[usize]) {
        let mask = CpuMask::try_from_cpus(targets.iter().copied().map(CpuId)).unwrap();
        self.inner.reachable.lock().unwrap().insert(irq, Ok(mask));
    }

    fn target(&self, irq: IrqId) -> IrqAffinity {
        self.inner
            .targets
            .lock()
            .unwrap()
            .get(&irq)
            .copied()
            .unwrap_or(IrqAffinity::Any)
    }

    fn set_current_cpu(&self, cpu: usize) {
        self.inner.current_cpu.store(cpu, Ordering::SeqCst);
    }

    fn set_online(&self, cpu: usize, online: bool) {
        self.inner.online.lock().unwrap()[cpu] = online;
    }

    fn set_in_irq(&self, in_irq: bool) {
        self.inner.in_irq.store(in_irq, Ordering::SeqCst);
    }

    fn set_unsupported_status(&self, unsupported: bool) {
        self.inner
            .unsupported_status
            .store(unsupported, Ordering::SeqCst);
    }

    fn fail_set_enabled(&self, irq: usize, cpu: Option<usize>, enabled: bool) {
        self.inner
            .fail_set_enabled
            .lock()
            .unwrap()
            .push((irq, cpu, enabled));
    }

    fn fail_set_affinity(&self) {
        self.inner.fail_set_affinity.store(true, Ordering::SeqCst);
    }

    fn set_line_enabled(&self, irq: usize, cpu: Option<usize>, enabled: bool) {
        let mut states = self.inner.line_enabled.lock().unwrap();
        if let Some((_, _, state)) = states
            .iter_mut()
            .find(|(entry_irq, entry_cpu, _)| *entry_irq == irq && *entry_cpu == cpu)
        {
            *state = enabled;
        } else {
            states.push((irq, cpu, enabled));
        }
    }

    fn calls(&self) -> Vec<OpCall> {
        self.inner.calls.lock().unwrap().clone()
    }

    fn clear_calls(&self) {
        self.inner.calls.lock().unwrap().clear();
    }

    fn set_line_state_from_calls(&self, irq: usize, cpu: Option<usize>, enabled: bool) {
        let mut states = self.inner.line_enabled.lock().unwrap();
        if let Some((_, _, state)) = states
            .iter_mut()
            .find(|(entry_irq, entry_cpu, _)| *entry_irq == irq && *entry_cpu == cpu)
        {
            *state = enabled;
        } else {
            states.push((irq, cpu, enabled));
        }
    }
}

impl IrqOps for MockOps {
    type LocalIrqState = ();

    fn current_cpu(&self) -> CpuId {
        CpuId(self.inner.current_cpu.load(Ordering::SeqCst))
    }

    fn cpu_online(&self, cpu: CpuId) -> bool {
        self.inner
            .online
            .lock()
            .unwrap()
            .get(cpu.0)
            .copied()
            .unwrap_or(false)
    }

    fn in_irq_context(&self) -> bool {
        self.inner.in_irq.load(Ordering::SeqCst)
    }

    fn local_irq_save(&self) -> Self::LocalIrqState {}

    fn local_irq_restore(&self, _state: Self::LocalIrqState) {}

    fn run_on_cpu_sync(
        &self,
        cpu: CpuId,
        f: unsafe fn(*mut ()),
        arg: *mut (),
    ) -> Result<(), IrqError> {
        self.inner.remote_calls.fetch_add(1, Ordering::SeqCst);
        let old = self.current_cpu();
        self.set_current_cpu(cpu.0);
        unsafe { f(arg) };
        self.set_current_cpu(old.0);
        Ok(())
    }

    fn set_enabled(&self, irq: IrqId, cpu: Option<CpuId>, enabled: bool) -> Result<(), IrqError> {
        let raw_irq = raw_irq(irq);
        self.inner.calls.lock().unwrap().push(OpCall::SetEnabled {
            irq: raw_irq,
            cpu: cpu.map(|cpu| cpu.0),
            enabled,
        });
        if self.inner.fail_set_enabled.lock().unwrap().contains(&(
            raw_irq,
            cpu.map(|cpu| cpu.0),
            enabled,
        )) {
            return Err(IrqError::Controller);
        }
        self.set_line_state_from_calls(raw_irq, cpu.map(|cpu| cpu.0), enabled);
        Ok(())
    }

    fn reachable_cpus(&self, irq: IrqId) -> Result<CpuMask, IrqError> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(OpCall::Reachable(irq));
        self.inner
            .reachable
            .lock()
            .unwrap()
            .get(&irq)
            .copied()
            .unwrap_or_else(|| {
                CpuMask::try_from_cpus((0..self.inner.online.lock().unwrap().len()).map(CpuId))
            })
    }

    fn set_affinity(&self, irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(OpCall::SetAffinity { irq, affinity });
        if self.inner.fail_set_affinity.load(Ordering::SeqCst) {
            return Err(IrqError::Controller);
        }
        self.inner.targets.lock().unwrap().insert(irq, affinity);
        Ok(())
    }

    fn is_enabled(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        let raw_irq = raw_irq(irq);
        self.inner.calls.lock().unwrap().push(OpCall::IsEnabled {
            irq: raw_irq,
            cpu: cpu.map(|cpu| cpu.0),
        });
        if self.inner.unsupported_status.load(Ordering::SeqCst) {
            return Err(IrqError::Unsupported);
        }
        Ok(self
            .inner
            .line_enabled
            .lock()
            .unwrap()
            .iter()
            .find(|(entry_irq, entry_cpu, _)| {
                *entry_irq == raw_irq && *entry_cpu == cpu.map(|cpu| cpu.0)
            })
            .map(|(_, _, enabled)| *enabled)
            .unwrap_or(true))
    }

    fn is_pending(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        let raw_irq = raw_irq(irq);
        self.inner.calls.lock().unwrap().push(OpCall::IsPending {
            irq: raw_irq,
            cpu: cpu.map(|cpu| cpu.0),
        });
        if self.inner.unsupported_status.load(Ordering::SeqCst) {
            return Err(IrqError::Unsupported);
        }
        Ok(false)
    }

    fn is_in_service(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        let raw_irq = raw_irq(irq);
        self.inner.calls.lock().unwrap().push(OpCall::IsInService {
            irq: raw_irq,
            cpu: cpu.map(|cpu| cpu.0),
        });
        if self.inner.unsupported_status.load(Ordering::SeqCst) {
            return Err(IrqError::Unsupported);
        }
        Ok(false)
    }

    fn wait_for_dispatch(&self) {
        if let Some(entered) = self.inner.dispatch_wait.lock().unwrap().take() {
            entered.send(()).unwrap();
        }
        self.relax();
    }

    fn relax(&self) {
        thread::yield_now();
    }
}

#[test]
fn request_restores_enabled_line_without_hal_enable() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

    let handle = registry.request(irq(30), count_request(&counter)).unwrap();

    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled { irq: 30, cpu: None },
            OpCall::SetEnabled {
                irq: 30,
                cpu: None,
                enabled: false,
            },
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
fn request_restores_disabled_line_without_hal_enable() {
    let ops = MockOps::with_cpus(1);
    ops.set_line_enabled(31, None, false);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

    let handle = registry.request(irq(31), count_request(&counter)).unwrap();

    assert!(!ops.calls().contains(&OpCall::SetEnabled {
        irq: 31,
        cpu: None,
        enabled: true,
    }));
    ops.set_unsupported_status(true);
    let status = registry.status(handle).unwrap();
    assert!(status.action_enabled);
    assert!(!status.line_enabled);
    assert_eq!(
        registry
            .dispatch(irq(31), CpuId(0), IrqOrigin::Kernel)
            .called,
        1
    );
}

#[test]
fn request_auto_enable_no_restores_line_but_keeps_action_disabled() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

    let handle = registry
        .request(irq(32), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled { irq: 32, cpu: None },
            OpCall::SetEnabled {
                irq: 32,
                cpu: None,
                enabled: false,
            },
            OpCall::SetEnabled {
                irq: 32,
                cpu: None,
                enabled: true,
            },
        ]
    );
    ops.set_unsupported_status(true);
    let status = registry.status(handle).unwrap();
    assert!(!status.action_enabled);
    assert!(status.line_enabled);
    assert_eq!(
        registry
            .dispatch(irq(32), CpuId(0), IrqOrigin::Kernel)
            .called,
        0
    );
}

#[test]
fn irq_request_exposes_auto_enable_mode() {
    let counter = AtomicUsize::new(0);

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
    let registry = Arc::new(Registry::new(MockOps::with_cpus(1)));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_entered = entered.clone();
    let callback_release = release.clone();
    let callback_calls = calls.clone();

    registry
        .request(
            irq(48),
            IrqRequest::new(move |_| {
                callback_calls.fetch_add(1, Ordering::SeqCst);
                callback_entered.wait();
                callback_release.wait();
                IrqReturn::Handled
            }),
        )
        .unwrap();

    let dispatch_registry = registry.clone();
    let dispatch_thread =
        thread::spawn(move || dispatch_registry.dispatch(irq(48), CpuId(0), IrqOrigin::Kernel));
    entered.wait();

    let nested = registry.dispatch(irq(48), CpuId(0), IrqOrigin::Kernel);
    assert!(!nested.handled);
    assert_eq!(nested.called, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    release.wait();
    let outcome = dispatch_thread.join().unwrap();
    assert!(outcome.handled);
    assert_eq!(outcome.called, 1);
}

#[test]
fn shared_request_leaves_the_live_line_untouched() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let first = AtomicUsize::new(0);
    let second = AtomicUsize::new(0);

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
    let first = AtomicUsize::new(0);
    let rejected = AtomicUsize::new(0);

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
fn failed_restore_after_request_drops_new_action() {
    let ops = MockOps::with_cpus(1);
    ops.fail_set_enabled(36, None, true);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

    let err = registry
        .request(irq(36), count_request(&counter))
        .unwrap_err();

    assert_eq!(err, IrqError::Controller);
    assert_eq!(
        ops.calls(),
        vec![
            OpCall::IsEnabled { irq: 36, cpu: None },
            OpCall::SetEnabled {
                irq: 36,
                cpu: None,
                enabled: false,
            },
            OpCall::SetEnabled {
                irq: 36,
                cpu: None,
                enabled: true,
            },
        ]
    );
    assert_eq!(
        registry
            .dispatch(irq(36), CpuId(0), IrqOrigin::Kernel)
            .called,
        0
    );
}

#[test]
fn failed_percpu_snapshot_restores_already_disabled_cpu_lines() {
    let ops = MockOps::with_cpus(2);
    ops.fail_set_enabled(37, Some(1), false);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);
    let mut cpus = CpuMask::empty();
    cpus.insert(CpuId(0));
    cpus.insert(CpuId(1));

    let err = registry
        .request(
            irq(37),
            count_request(&counter).scope(IrqScope::PerCpu { cpus }),
        )
        .unwrap_err();

    assert_eq!(err, IrqError::Controller);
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
    let counter = AtomicUsize::new(0);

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
fn same_hwirq_in_different_domains_are_independent_descriptors() {
    let ops = MockOps::with_cpus(4);
    let registry = Registry::new(ops.clone());
    let first = AtomicUsize::new(0);
    let second = AtomicUsize::new(0);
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
fn dynamic_shared_actions_all_dispatch() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops);
    let mut counters = Vec::new();

    for _ in 0..64 {
        counters.push(Box::new(AtomicUsize::new(0)));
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
    let handled_counter = AtomicUsize::new(0);
    let wake_counter = AtomicUsize::new(0);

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
    let registry = Registry::new(MockOps::with_cpus(1));
    let disabled_or_freed = AtomicUsize::new(0);
    let peer = AtomicUsize::new(0);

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

    registry.free(disabled_or_freed_handle).unwrap();
    let outcome = registry.dispatch(irq(23), CpuId(0), IrqOrigin::Kernel);
    assert!(outcome.handled);
    assert!(!outcome.wake);
    assert_eq!(outcome.called, 1);
    assert_eq!(disabled_or_freed.load(Ordering::SeqCst), 0);
    assert_eq!(peer.load(Ordering::SeqCst), 2);
}

#[test]
fn exclusive_and_shared_conflict() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let counter = AtomicUsize::new(0);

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
    let counter = AtomicUsize::new(0);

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
            OpCall::SetAffinity {
                irq: irq(41),
                affinity: IrqAffinity::Fixed(CpuId(1)),
            },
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
    let counter = AtomicUsize::new(0);

    ops.set_online(1, false);
    assert_eq!(
        registry.request(
            irq(42),
            count_request(&counter).placement(IrqPlacement::Fixed(CpuId(1))),
        ),
        Err(IrqError::CpuOffline)
    );

    ops.set_online(1, true);
    ops.fail_set_affinity();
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

#[test]
fn global_shared_actions_keep_independent_execution_contracts() {
    let registry = Registry::new(MockOps::with_cpus(2));
    let first = AtomicUsize::new(0);
    let second = AtomicUsize::new(0);

    registry
        .request(irq(44), count_request(&first).share_mode(ShareMode::Shared))
        .unwrap();

    let second_address = (&second as *const AtomicUsize) as usize;
    registry
        .request(
            irq(44),
            IrqRequest::new_concurrent(move |_| {
                let counter = unsafe { &*(second_address as *const AtomicUsize) };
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

#[test]
fn free_waits_for_inflight_dispatch_and_detaches_action() {
    struct Blocker {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        calls: AtomicUsize,
    }

    let ops = MockOps::with_cpus(1);
    let (entered, waiting) = std::sync::mpsc::channel();
    *ops.inner.dispatch_wait.lock().unwrap() = Some(entered);
    let registry = Arc::new(Registry::new(ops));
    let blocker = Arc::new(Blocker {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
        calls: AtomicUsize::new(0),
    });
    let handler_blocker = blocker.clone();
    let handle = registry
        .request(
            irq(11),
            IrqRequest::new(move |_| {
                handler_blocker.calls.fetch_add(1, Ordering::SeqCst);
                handler_blocker.entered.wait();
                handler_blocker.release.wait();
                IrqReturn::Handled
            }),
        )
        .unwrap();

    let dispatch_registry = registry.clone();
    let dispatch_thread =
        thread::spawn(move || dispatch_registry.dispatch(irq(11), CpuId(0), IrqOrigin::Kernel));

    blocker.entered.wait();

    let free_registry = registry.clone();
    let free_thread = thread::spawn(move || free_registry.free(handle));

    let observed = waiting.recv_timeout(Duration::from_secs(2));

    blocker.release.wait();
    assert!(dispatch_thread.join().unwrap().handled);
    free_thread.join().unwrap().unwrap();
    observed.expect("must wait for the in-flight dispatch before returning");

    let outcome = registry.dispatch(irq(11), CpuId(0), IrqOrigin::Kernel);
    assert!(!outcome.handled);
    assert_eq!(outcome.called, 0);
    assert_eq!(blocker.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn non_reentrant_action_skips_nested_dispatch() {
    struct Blocker {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        calls: AtomicUsize,
    }

    let registry = Arc::new(Registry::new(MockOps::with_cpus(1)));
    let blocker = Arc::new(Blocker {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
        calls: AtomicUsize::new(0),
    });
    let handler_blocker = blocker.clone();
    registry
        .request(
            irq(44),
            IrqRequest::new(move |_| {
                handler_blocker.calls.fetch_add(1, Ordering::SeqCst);
                handler_blocker.entered.wait();
                handler_blocker.release.wait();
                IrqReturn::Handled
            })
            .execution(IrqExecution::NonReentrant),
        )
        .unwrap();

    let dispatch_registry = registry.clone();
    let dispatch_thread =
        thread::spawn(move || dispatch_registry.dispatch(irq(44), CpuId(0), IrqOrigin::Kernel));
    blocker.entered.wait();

    let nested = registry.dispatch(irq(44), CpuId(0), IrqOrigin::Kernel);
    assert!(!nested.handled);
    assert_eq!(nested.called, 0);
    assert_eq!(blocker.calls.load(Ordering::SeqCst), 1);

    blocker.release.wait();
    let outcome = dispatch_thread.join().unwrap();
    assert!(outcome.handled);
    assert_eq!(outcome.called, 1);
}

#[test]
fn synchronize_waits_for_inflight_dispatch() {
    struct Blocker {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    let ops = MockOps::with_cpus(1);
    let (entered, waiting) = std::sync::mpsc::channel();
    *ops.inner.dispatch_wait.lock().unwrap() = Some(entered);
    let registry = Arc::new(Registry::new(ops));
    let blocker = Arc::new(Blocker {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
    });
    let handler_blocker = blocker.clone();
    let handle = registry
        .request(
            irq(45),
            IrqRequest::new(move |_| {
                handler_blocker.entered.wait();
                handler_blocker.release.wait();
                IrqReturn::Handled
            }),
        )
        .unwrap();

    let dispatch_registry = registry.clone();
    let dispatch_thread =
        thread::spawn(move || dispatch_registry.dispatch(irq(45), CpuId(0), IrqOrigin::Kernel));
    blocker.entered.wait();

    let sync_registry = registry.clone();
    let sync_thread = thread::spawn(move || sync_registry.synchronize(handle));
    let observed = waiting.recv_timeout(Duration::from_secs(2));

    blocker.release.wait();
    dispatch_thread.join().unwrap();
    sync_thread.join().unwrap().unwrap();
    observed.expect("must wait for the in-flight dispatch before returning");
}

#[test]
fn per_cpu_action_dispatches_only_on_matching_cpu() {
    let registry = Registry::new(MockOps::with_cpus(4));
    let counter = AtomicUsize::new(0);
    let cpus = CpuMask::from_cpu(CpuId(2));

    registry
        .request(
            irq(9),
            count_request(&counter).scope(IrqScope::PerCpu { cpus }),
        )
        .unwrap();

    assert_eq!(
        registry
            .dispatch(irq(9), CpuId(0), IrqOrigin::Kernel)
            .called,
        0
    );
    assert_eq!(
        registry
            .dispatch(irq(9), CpuId(2), IrqOrigin::Kernel)
            .called,
        1
    );
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[test]
fn per_cpu_concurrent_action_allows_parallel_dispatch_on_different_cpus() {
    struct Blocker {
        entered: std::sync::mpsc::Sender<CpuId>,
        release: Barrier,
        calls: AtomicUsize,
    }

    let registry = Arc::new(Registry::new(MockOps::with_cpus(4)));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let blocker = Arc::new(Blocker {
        entered: entered_tx,
        release: Barrier::new(3),
        calls: AtomicUsize::new(0),
    });
    let mut cpus = CpuMask::empty();
    cpus.insert(CpuId(1));
    cpus.insert(CpuId(2));
    let handler_blocker = blocker.clone();

    registry
        .request(
            irq(49),
            IrqRequest::new_concurrent(move |ctx| {
                handler_blocker.calls.fetch_add(1, Ordering::SeqCst);
                handler_blocker.entered.send(ctx.cpu).unwrap();
                handler_blocker.release.wait();
                IrqReturn::Handled
            })
            .scope(IrqScope::PerCpu { cpus }),
        )
        .unwrap();

    let dispatch_registry = registry.clone();
    let first =
        thread::spawn(move || dispatch_registry.dispatch(irq(49), CpuId(1), IrqOrigin::Kernel));
    assert_eq!(entered_rx.recv().unwrap(), CpuId(1));

    let dispatch_registry = registry.clone();
    let second =
        thread::spawn(move || dispatch_registry.dispatch(irq(49), CpuId(2), IrqOrigin::Kernel));
    assert_eq!(
        entered_rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        CpuId(2)
    );
    blocker.release.wait();
    let first = first.join().unwrap();
    let second = second.join().unwrap();

    assert_eq!(first.called, 1);
    assert_eq!(second.called, 1);
    assert_eq!(blocker.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn remote_per_cpu_enable_uses_run_on_cpu_sync() {
    let ops = MockOps::with_cpus(4);
    ops.set_current_cpu(0);
    ops.set_line_enabled(12, Some(2), false);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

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
    let counter = AtomicUsize::new(0);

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
    let counter = AtomicUsize::new(0);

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
    let counter = AtomicUsize::new(0);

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
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);
    let mut cpus = CpuMask::empty();
    cpus.insert(CpuId(2));
    cpus.insert(CpuId(3));

    let handle = registry
        .request(
            irq(19),
            count_request(&counter)
                .scope(IrqScope::PerCpu { cpus })
                .auto_enable(AutoEnable::No),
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
    registry.cpu_online(CpuId(2)).unwrap();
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
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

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

    registry.enable(handle).unwrap();
    registry.free(handle).unwrap();

    assert!(ops.calls().contains(&OpCall::SetEnabled {
        irq: 17,
        cpu: Some(0),
        enabled: false,
    }));
}

#[test]
fn status_queries_controller_state() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);

    let handle = registry
        .request(irq(14), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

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
    let counter = AtomicUsize::new(0);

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

#[derive(Clone)]
struct BlockingLineOps {
    inner: Arc<BlockingLineInner>,
}

struct BlockingLineInner {
    false_entered: Barrier,
    false_release: Barrier,
    block_false_once: AtomicBool,
    line_enabled: AtomicBool,
    calls: Mutex<Vec<OpCall>>,
}

impl BlockingLineOps {
    fn new() -> Self {
        Self {
            inner: Arc::new(BlockingLineInner {
                false_entered: Barrier::new(2),
                false_release: Barrier::new(2),
                block_false_once: AtomicBool::new(false),
                line_enabled: AtomicBool::new(false),
                calls: Mutex::new(Vec::new()),
            }),
        }
    }

    fn block_next_disable(&self) {
        self.inner.block_false_once.store(true, Ordering::SeqCst);
    }
}

impl IrqOps for BlockingLineOps {
    type LocalIrqState = ();

    fn current_cpu(&self) -> CpuId {
        CpuId(0)
    }

    fn cpu_online(&self, cpu: CpuId) -> bool {
        cpu.0 == 0
    }

    fn in_irq_context(&self) -> bool {
        false
    }

    fn local_irq_save(&self) -> Self::LocalIrqState {}

    fn local_irq_restore(&self, _state: Self::LocalIrqState) {}

    fn run_on_cpu_sync(
        &self,
        _cpu: CpuId,
        _f: unsafe fn(*mut ()),
        _arg: *mut (),
    ) -> Result<(), IrqError> {
        unreachable!("test only uses the current CPU")
    }

    fn set_enabled(&self, irq: IrqId, cpu: Option<CpuId>, enabled: bool) -> Result<(), IrqError> {
        let raw_irq = raw_irq(irq);
        self.inner.calls.lock().unwrap().push(OpCall::SetEnabled {
            irq: raw_irq,
            cpu: cpu.map(|cpu| cpu.0),
            enabled,
        });
        if !enabled && self.inner.block_false_once.swap(false, Ordering::SeqCst) {
            self.inner.false_entered.wait();
            self.inner.false_release.wait();
        }
        self.inner.line_enabled.store(enabled, Ordering::SeqCst);
        Ok(())
    }

    fn set_affinity(&self, irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(OpCall::SetAffinity { irq, affinity });
        Ok(())
    }

    fn is_enabled(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn is_pending(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn is_in_service(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn relax(&self) {
        thread::yield_now();
    }
}

#[test]
fn stale_disable_does_not_override_concurrent_enable() {
    let ops = BlockingLineOps::new();
    let registry = Arc::new(Registry::new(ops.clone()));
    let first = AtomicUsize::new(0);
    let second = AtomicUsize::new(0);

    let first = registry
        .request(irq(21), count_request(&first).share_mode(ShareMode::Shared))
        .unwrap();
    registry.enable(first).unwrap();
    let second = registry
        .request(
            irq(21),
            count_request(&second)
                .share_mode(ShareMode::Shared)
                .auto_enable(AutoEnable::No),
        )
        .unwrap();

    ops.block_next_disable();
    let disable_registry = registry.clone();
    let disable_thread = thread::spawn(move || disable_registry.disable(first));
    ops.inner.false_entered.wait();

    registry.enable(second).unwrap();
    ops.inner.false_release.wait();
    disable_thread.join().unwrap().unwrap();

    assert!(ops.inner.line_enabled.load(Ordering::SeqCst));
}

#[test]
fn disabling_one_shared_action_keeps_line_enabled_until_last_action() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let first = AtomicUsize::new(0);
    let second = AtomicUsize::new(0);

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
fn handler_can_report_wake_outcome() {
    let registry = Registry::new(MockOps::with_cpus(1));
    let counter = AtomicUsize::new(0);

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

#[test]
fn free_from_irq_context_is_rejected() {
    let ops = MockOps::with_cpus(1);
    let registry = Registry::new(ops.clone());
    let counter = AtomicUsize::new(0);
    let handle = registry
        .request(irq(16), count_request(&counter).auto_enable(AutoEnable::No))
        .unwrap();

    ops.set_in_irq(true);
    assert_eq!(registry.free(handle), Err(IrqError::InIrqContext));
    ops.set_in_irq(false);
    registry.free(handle).unwrap();
}
