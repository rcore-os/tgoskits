//! Deterministic ownership checks. CPU numbers here are binding identities.
extern crate std;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    vec::Vec,
};

use RetirementStep::{Disable, Invalidate, Unbind};

use super::{
    Backend, Bindings, GuestMode, RetirementFailure, RetirementStep, RetryFailure, with_bound,
};

#[derive(Default)]
struct Trace<'a> {
    cpu: usize,
    steps: Vec<RetirementStep>,
    failures: Vec<RetirementStep>,
    retry_cpu: Option<usize>,
    fail_load: bool,
    retained: Option<RetirementFailure<usize>>,
    isolation: Option<Isolation<'a>>,
}

impl Trace<'_> {
    fn step(&mut self, step: RetirementStep) -> Result<(), usize> {
        self.steps.push(step);
        if self.failures.last() == Some(&step) {
            self.failures.pop();
            return Err(self.steps.len());
        }
        Ok(())
    }
}

impl Backend for Trace<'_> {
    type Error = usize;

    fn load(&mut self) -> Result<(), usize> {
        if self.fail_load { Err(0) } else { Ok(()) }
    }

    fn invalidate(&mut self) -> Result<(), usize> {
        self.step(Invalidate)
    }

    fn unload(&mut self) -> Result<(), usize> {
        self.step(Unbind)
    }

    fn disable(&mut self) -> Result<(), usize> {
        self.step(Disable)
    }

    fn retry_cpu(&self, _: RetirementStep, _: &usize) -> Option<usize> {
        self.retry_cpu
    }

    fn quarantine(
        &mut self,
        failure: RetirementFailure<usize>,
    ) -> Result<usize, RetirementFailure<usize>> {
        let Some(slot) = self.isolation.take() else {
            return Err(failure);
        };
        let error = failure.first;
        *slot.host = Some((failure, slot.lease));
        Ok(error)
    }

    fn retirement_failed(&mut self, error: RetirementFailure<usize>) -> ! {
        // Test-only escape to inspect the record. Production never unwinds.
        self.retained = Some(error);
        panic!("binding retained");
    }
}

#[test]
fn a_partial_load_undoes_only_the_local_enable() {
    let mut trace = Trace {
        fail_load: true,
        ..Trace::default()
    };
    let clock = Bindings::new();
    let id = clock.try_begin(3).unwrap();
    assert_eq!(with_bound(id, &mut trace, |_| 42), Err(0));
    assert_eq!(trace.steps, [Disable]);
    assert!(!clock.active());
}

#[test]
fn retiring_after_entry_error_retries_only_the_failed_step() {
    let clock = Bindings::new();
    for (step, expected) in [
        (Invalidate, [Invalidate, Invalidate, Unbind, Disable]),
        (Unbind, [Invalidate, Unbind, Unbind, Disable]),
        (Disable, [Invalidate, Unbind, Disable, Disable]),
    ] {
        let mut trace = Trace {
            failures: Vec::from([step]),
            retry_cpu: Some(2),
            ..Trace::default()
        };
        let result = with_bound(clock.try_begin(2).unwrap(), &mut trace, |_| Err::<(), _>(7));
        assert_eq!(result, Ok(Err(7)));
        assert_eq!(trace.steps, expected);
        assert!(trace.retained.is_none());
        assert!(!clock.active());
    }
}

#[test]
fn repeated_failure_blocks_success_and_retains_the_original_binding() {
    let mode = GuestMode::new();
    for (step, expected) in [
        (Invalidate, &[Invalidate, Invalidate][..]),
        (Unbind, &[Invalidate, Unbind, Unbind][..]),
        (Disable, &[Invalidate, Unbind, Disable, Disable][..]),
    ] {
        let clock = Bindings::new();
        let older = clock.try_begin(5).unwrap().id;
        let binding = clock.try_begin(5).unwrap();
        let id = binding.id;
        let mut trace = Trace {
            failures: Vec::from([step, step]),
            retry_cpu: Some(5),
            ..Trace::default()
        };
        let returned = catch_unwind(AssertUnwindSafe(|| {
            with_bound(binding, &mut trace, |_| {
                let entry = mode.enter(5, || false);
                assert!(!mode.exit_pending_on(5));
                assert_eq!(mode.request_exit(1), Some(5));
                assert_eq!(mode.request_exit(2), None);
                assert!(mode.exit_pending_on(5));
                assert!(!mode.exit_pending_on(2));
                drop(entry);
                assert!(!mode.exit_pending_on(5));
                assert!(mode.outside());
                assert!(clock.try_begin(7).is_none());
                42
            })
        }));
        assert!(returned.is_err());
        assert!(clock.try_begin(7).is_none());
        assert_eq!(trace.steps, expected);
        let failure = trace.retained.unwrap();
        assert_ne!(failure.binding, older);
        assert_eq!(failure.binding, id);
        assert_eq!(failure.step, step);
        assert!(failure.loaded);
        assert_eq!(failure.first, expected.len() - 1);
        assert_eq!(failure.retry, RetryFailure::Failed(expected.len()));
    }
}

#[test]
fn migration_blocks_retry_even_during_partial_load_cleanup() {
    let clock = Bindings::new();
    let mut trace = Trace {
        fail_load: true,
        failures: Vec::from([Disable]),
        retry_cpu: Some(4),
        ..Trace::default()
    };
    let binding = clock.try_begin(2).unwrap();
    let id = binding.id;
    let result = catch_unwind(AssertUnwindSafe(|| with_bound(binding, &mut trace, |_| ())));
    assert!(result.is_err());
    assert_eq!(trace.steps, [Disable]);
    assert!(clock.try_begin(2).is_none());
    let failure = trace.retained.unwrap();
    assert_eq!(failure.binding, id);
    assert!(!failure.loaded);
    assert_eq!(failure.retry, RetryFailure::WrongCpu(4));
}

#[test]
fn no_retry_without_a_backend_guarantee() {
    let mut trace = Trace {
        failures: Vec::from([Invalidate]),
        ..Trace::default()
    };
    let clock = Bindings::new();
    let id = clock.try_begin(0).unwrap();
    let returned = catch_unwind(AssertUnwindSafe(|| with_bound(id, &mut trace, |_| ())));
    assert!(returned.is_err());
    assert!(clock.try_begin(7).is_none());
    assert_eq!(trace.steps, [Invalidate]);
    assert_eq!(trace.retained.unwrap().retry, RetryFailure::NotPermitted);
}

// A permanent host slot, independent of all caller-owned handles. A lease
// covers the execution owner and both classes of hardware-visible memory.
struct HardwareLease {
    owner: super::Vcpu,
    control: Arc<[u8; 16]>,
    mapping: Arc<[u8; 16]>,
}

struct Isolation<'a> {
    lease: Arc<HardwareLease>,
    host: &'a mut Option<(RetirementFailure<usize>, Arc<HardwareLease>)>,
}

#[test]
fn isolated_failure_keeps_hardware_alive_after_last_caller_closes() {
    let mut host = None;
    let caller = Arc::new(HardwareLease {
        owner: super::Vcpu::new(),
        control: Arc::new([1; 16]),
        mapping: Arc::new([2; 16]),
    });
    let control = Arc::downgrade(&caller.control);
    let mapping = Arc::downgrade(&caller.mapping);
    let mut trace = Trace {
        failures: Vec::from([Unbind, Unbind]),
        retry_cpu: Some(3),
        isolation: Some(Isolation {
            lease: Arc::clone(&caller),
            host: &mut host,
        }),
        ..Trace::default()
    };
    let vm = super::Vm::new();
    let cpus = super::CpuSet::new();
    cpus.mark_enabled(3);
    trace.cpu = 3;
    let mut session = vm.begin_run::<()>(&caller.owner).unwrap();
    let result = session.run_once(&cpus, None, &mut trace, |_, _| 42);
    drop(session);

    // Never publish the successful run or repeat invalidation on this path.
    assert_eq!(result, Err(super::RunError::Backend(2)));
    assert_eq!(trace.steps, [Invalidate, Unbind, Unbind]);
    drop(trace);
    drop(caller);
    let (failure, lease) = host.as_ref().unwrap();
    assert_eq!(failure.binding.cpu(), 3);
    assert_eq!(failure.step, Unbind);
    assert_eq!(failure.retry, RetryFailure::Failed(3));
    assert!(lease.owner.bound());
    assert!(vm.begin_run::<()>(&lease.owner).is_none());
    assert!(control.upgrade().is_some());
    assert!(mapping.upgrade().is_some());
    // Dropping only the test fixture proves that the host was the last owner.
    drop(host);
    assert!(control.upgrade().is_none());
    assert!(mapping.upgrade().is_none());
}

impl super::HostOps for Trace<'_> {
    fn with_pin<T>(&mut self, operation: impl FnOnce(&mut Self, usize) -> T) -> T {
        operation(self, self.cpu)
    }
}

#[test]
fn session_keeps_one_effect_across_maintenance_and_rejects_cross_cpu_reentry() {
    use super::{CpuSet, RunError, VcpuRunResult, Vm, VmExit};

    let (vm, vcpu, sibling) = (Vm::new(), super::Vcpu::new(), super::Vcpu::new());
    let cpus = CpuSet::new();
    let mut host = Trace {
        cpu: 3,
        ..Trace::default()
    };
    let mut runner = vm.begin_run(&vcpu).unwrap();
    assert!(vm.begin_run::<()>(&vcpu).is_none());
    let mut other = vm.begin_run::<()>(&sibling).unwrap();
    runner.defer(0x5a).unwrap();
    assert_eq!(runner.defer(0xff), Err(0xff));
    assert!(!cpus.mark_enabled(usize::MAX));
    assert_eq!(
        runner.run_once(&cpus, None, &mut host, |_, _| ()),
        Err(RunError::CpuUnavailable(3))
    );
    assert!(cpus.mark_enabled(3));
    assert!(cpus.mark_enabled(7));
    assert_eq!(
        runner.run_once(&cpus, Some(7), &mut host, |_, _| ()),
        Err(RunError::CpuUnavailable(3))
    );
    host.fail_load = true;
    assert_eq!(
        runner.run_once(&cpus, None, &mut host, |_, _| ()),
        Err(RunError::Backend(0))
    );
    host.fail_load = false;

    // A root change may bind while admission is closed but cannot enter.
    runner
        .run_once(&cpus, None, &mut host, |_, loaded| {
            let result = loaded.enter::<(), ()>(|| false, || false, |_| panic!("closed VM"));
            assert!(matches!(result, Ok(VcpuRunResult::Retry)));
        })
        .unwrap();
    vm.open();
    let result = runner.run_once(&cpus, None, &mut host, |host, loaded| {
        assert_eq!(
            other.run_once(&cpus, None, host, |_, _| ()),
            Err(RunError::CpuUnavailable(3))
        );
        let result = loaded.enter::<(), ()>(|| false, || false, |_| panic!("pending read"));
        assert!(matches!(result, Ok(VcpuRunResult::Retry)));
        assert_eq!(loaded.take_completion(), Some(0x5a));
        loaded.enter(
            || false,
            || false,
            |again| {
                assert!(again());
                vm.close();
                assert!(!again());
                Ok::<_, ()>(VmExit::<()>::Halt)
            },
        )
    });
    assert!(matches!(
        result,
        Ok(Ok(VcpuRunResult::VmExit(VmExit::Halt)))
    ));
    assert!(!vcpu.bound());
    assert!(vm.begin_run::<()>(&vcpu).is_none());

    // Only a *new* successfully pinned interval may move to another CPU.
    host.cpu = 7;
    vm.open();
    runner
        .run_once(&cpus, None, &mut host, |_, loaded| {
            assert!(loaded.take_completion().is_none());
            vm.close();
            let result = loaded.enter::<(), ()>(|| false, || false, |_| panic!("closed VM"));
            assert!(matches!(result, Ok(VcpuRunResult::Retry)));
            vm.open();
            let result = loaded.enter(
                || false,
                || false,
                |again| {
                    assert_eq!(vcpu.mode().request_exit(3), Some(7));
                    assert!(!again());
                    Err::<(), _>(1)
                },
            );
            assert!(matches!(result, Err(1)));
        })
        .unwrap();
    drop(runner);
    assert!(vm.begin_run::<()>(&vcpu).is_some());
    assert!(other.run_once(&cpus, None, &mut host, |_, _| ()).is_ok());
}

#[test]
fn quarantined_session_fences_the_cpu_and_retains_both_invalidation_targets() {
    use super::{CpuSet, RunError, Vcpu, Vm};
    let vm = Vm::new();
    let mut host = None;
    let owner = Arc::new(HardwareLease {
        owner: Vcpu::new(),
        control: Arc::new([1; 16]),
        mapping: Arc::new([2; 16]),
    });
    let cpus = CpuSet::new();
    cpus.mark_enabled(2);
    cpus.mark_enabled(4);
    let mut backend = Trace {
        cpu: 2,
        failures: Vec::from([Unbind]),
        isolation: Some(Isolation {
            lease: owner.clone(),
            host: &mut host,
        }),
        ..Trace::default()
    };
    let mut runner = vm.begin_run::<()>(&owner.owner).unwrap();
    assert_eq!(
        runner.run_once(&cpus, None, &mut backend, |_, _| 42),
        Err(RunError::Backend(2))
    );
    drop(runner);
    assert!(vm.begin_run::<()>(&owner.owner).is_none());
    let sibling = Vcpu::new();
    let mut next = vm.begin_run::<()>(&sibling).unwrap();
    assert_eq!(
        next.run_once(&cpus, None, &mut backend, |_, _| ()),
        Err(RunError::CpuUnavailable(2))
    );
    backend.cpu = 4;
    assert!(next.run_once(&cpus, None, &mut backend, |_, _| ()).is_ok());
    let mut visited = Vec::new();
    let result = cpus.invalidate_all(|cpu| {
        visited.push(cpu);
        if cpu == 4 { Err(cpu) } else { Ok(()) }
    });
    assert_eq!(result, Err(4));
    assert_eq!(visited, [2, 4]);
}

#[test]
fn cpu_ownership_survives_failed_setup_and_requires_explicit_local_shutdown() {
    use core::cell::Cell;

    use axvm_types::{VmArchPerCpuOps, VmBackendError, VmBackendResult};

    // One test-local observer, including for intentionally retained backends.
    std::thread_local! {
        static DISABLES: Cell<usize> = const { Cell::new(0) };
        static RELEASES: Cell<usize> = const { Cell::new(0) };
    }

    struct Cpu {
        enabled: bool,
        fail_disable: bool,
    }
    impl Drop for Cpu {
        fn drop(&mut self) {
            RELEASES.set(RELEASES.get() + 1);
        }
    }
    impl VmArchPerCpuOps for Cpu {
        fn new(cpu: usize) -> VmBackendResult<Self> {
            if cpu == 1 {
                Err(VmBackendError::InvalidState)
            } else {
                Ok(Self {
                    enabled: false,
                    fail_disable: cpu == 5,
                })
            }
        }
        fn is_enabled(&self) -> bool {
            self.enabled
        }
        fn hardware_enable(&mut self) -> VmBackendResult {
            self.enabled = true;
            Ok(())
        }
        fn hardware_disable(&mut self) -> VmBackendResult {
            DISABLES.set(DISABLES.get() + 1);
            if self.fail_disable {
                return Err(VmBackendError::Unsupported);
            }
            self.enabled = false;
            Ok(())
        }
    }
    let cpus = super::CpuSet::new();
    let mut state = super::CpuState::<Cpu>::empty();
    assert!(state.init(usize::MAX).is_err());
    assert!(state.init(1).is_err());
    assert!(state.enable(1, &cpus, |_| {}).is_err());
    state.init(3).unwrap();
    assert!(state.init(2).is_err());
    assert!(state.enable(2, &cpus, |_| {}).is_err());
    state
        .enable(3, &cpus, |arch| {
            assert!(arch.is_enabled());
            assert!(!cpus.enabled(3));
        })
        .unwrap();

    // After the pin ends, destruction may run anywhere. It must neither
    // touch local hardware nor free the lease still used by the home CPU.
    let result = catch_unwind(|| drop(state));
    assert_eq!(DISABLES.get(), 0);
    assert_eq!(RELEASES.get(), 0);
    assert!(result.is_err());
    assert!(!cpus.enabled(3));
    assert!(!cpus.mark_enabled(3));

    // Even when an in-flight binding retires normally after a caught host
    // fault, releasing its CPU lease must not clear the permanent fence.
    let mut live = super::CpuState::<Cpu>::empty();
    live.init(6).unwrap();
    live.enable(6, &cpus, |_| {}).unwrap();
    let mut host = Trace {
        cpu: 6,
        ..Trace::default()
    };
    let (vm, vcpu) = (super::Vm::new(), super::Vcpu::new());
    let mut runner = vm.begin_run::<()>(&vcpu).unwrap();
    runner
        .run_once(&cpus, None, &mut host, |_, _| {
            assert!(catch_unwind(|| drop(live)).is_err());
        })
        .unwrap();
    assert!(!cpus.mark_enabled(6));
    assert_eq!(
        runner.run_once(&cpus, None, &mut host, |_, _| ()),
        Err(super::RunError::CpuUnavailable(6))
    );
    assert_eq!(DISABLES.get(), 0);
    assert_eq!(RELEASES.get(), 0);

    for (home, pinned, result, attempts) in [
        (2, 4, Err(VmBackendError::InvalidState), 0),
        (4, 4, Ok(()), 1),
        (5, 5, Err(VmBackendError::Unsupported), 1),
    ] {
        DISABLES.set(0);
        RELEASES.set(0);
        let mut state = super::CpuState::<Cpu>::empty();
        state.init(home).unwrap();
        state.enable(home, &cpus, |_| {}).unwrap();
        let mut host = Trace {
            cpu: home,
            ..Trace::default()
        };
        let (vm, vcpu) = (super::Vm::new(), super::Vcpu::new());
        let mut runner = vm.begin_run::<()>(&vcpu).unwrap();
        runner
            .run_once(&cpus, None, &mut host, |host, _| {
                assert_eq!(state.disable(host), Err(VmBackendError::ResourceBusy));
                assert!(cpus.enabled(home));
            })
            .unwrap();
        let mut visited = Vec::new();
        cpus.invalidate_all(|cpu| {
            visited.push(cpu);
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(visited, [home]);

        host.cpu = pinned;
        assert_eq!(state.disable(&mut host), result);
        assert!(state.disable(&mut host).is_err());
        assert!(!cpus.enabled(home));
        if result.is_err() {
            assert!(!cpus.mark_enabled(home));
            assert!(state.enable(home, &cpus, |_| {}).is_err());
        }
        drop(state);
        assert_eq!(DISABLES.get(), attempts);
        assert_eq!(RELEASES.get(), usize::from(result.is_ok()));
    }
}
