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
                assert_eq!(mode.request_exit(1), Some(5));
                drop(entry);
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
    owner: Bindings,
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
        owner: Bindings::new(),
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
    let id = caller.owner.try_begin(3).unwrap();
    let result = with_bound(id, &mut trace, |_| 42);

    // Never publish the successful run or repeat invalidation on this path.
    assert_eq!(result, Err(2));
    assert_eq!(trace.steps, [Invalidate, Unbind, Unbind]);
    drop(trace);
    drop(caller);
    let (failure, lease) = host.as_ref().unwrap();
    assert_eq!(failure.binding.cpu(), 3);
    assert_eq!(failure.step, Unbind);
    assert_eq!(failure.retry, RetryFailure::Failed(3));
    assert!(lease.owner.try_begin(3).is_none());
    assert!(lease.owner.try_begin(7).is_none());
    assert!(control.upgrade().is_some());
    assert!(mapping.upgrade().is_some());
    // Dropping only the test fixture proves that the host was the last owner.
    drop(host);
    assert!(control.upgrade().is_none());
    assert!(mapping.upgrade().is_none());
}
