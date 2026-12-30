//! Common deterministic controller fixture for the registry integration tests.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use irq_framework::{
    AutoEnable, CpuId, CpuMask, DeferredActivation, HwIrq, IrqAffinity, IrqDomainId, IrqError,
    IrqExecution, IrqId, IrqLineState, IrqOps, IrqOrigin, IrqPlacement, IrqRequest, IrqReturn,
    IrqScope, Registry, ShareMode, ThreadedRoute,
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

fn count_request(counter: &Arc<AtomicUsize>) -> IrqRequest {
    let counter = counter.clone();
    IrqRequest::new(move |ctx| {
        assert!(ctx.irq.hwirq.0 > 0);
        counter.fetch_add(1, Ordering::SeqCst);
        IrqReturn::Handled
    })
}

fn wake_request(counter: &Arc<AtomicUsize>) -> IrqRequest {
    let counter = counter.clone();
    IrqRequest::new(move |_| {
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
    migrate_after_lookup: AtomicBool,
    in_irq: AtomicBool,
    unsupported_status: AtomicBool,
    online: Mutex<Vec<bool>>,
    pending: Mutex<Option<(IrqId, CpuId)>>,
    reachable: Mutex<BTreeMap<IrqId, Result<CpuMask, IrqError>>>,
    targets: Mutex<BTreeMap<IrqId, IrqAffinity>>,
    lines: Mutex<BTreeMap<(IrqId, Option<usize>), bool>>,
    calls: Mutex<Vec<OpCall>>,
    failures: Mutex<VecDeque<(OpCall, IrqError)>>,
    pause: Mutex<Option<Pause>>,
    on_unlock: Mutex<Option<Box<dyn Fn() -> bool + Send>>>,
    remote_calls: AtomicUsize,
}

struct Pause {
    at: OpCall,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

struct Rendezvous {
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl Rendezvous {
    fn wait(&self) {
        self.entered
            .recv_timeout(Duration::from_secs(5))
            .expect("operation never reached the barrier");
    }

    fn resume(self) {
        self.release.send(()).unwrap();
    }

    // A completed control operation drops its unused pause. In that case
    // deliver the held claim after the premature handoff, without a timeout.
    fn reached_before_return(&self) -> bool {
        match self.entered.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => true,
            Err(mpsc::RecvTimeoutError::Disconnected) => false,
            Err(error) => panic!("control operation did not progress: {error}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpCall {
    SetEnabled {
        irq: usize,
        cpu: Option<usize>,
        enabled: bool,
    },
    WaitForDispatch,
    Synchronize(CpuId),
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

    fn fail(&self, at: OpCall, error: IrqError) {
        self.inner.failures.lock().unwrap().push_back((at, error));
    }

    fn fail_set_enabled(&self, irq: usize, cpu: Option<usize>, enabled: bool) {
        self.fail(
            OpCall::SetEnabled { irq, cpu, enabled },
            IrqError::Controller,
        );
    }

    fn pause_at(&self, at: OpCall) -> Rendezvous {
        let (entered, observed) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let pause = Pause {
            at,
            entered,
            release,
        };
        assert!(self.inner.pause.lock().unwrap().replace(pause).is_none());
        Rendezvous {
            entered: observed,
            release: resume,
        }
    }

    fn rendezvous(&self, call: OpCall) {
        let pause = self.inner.pause.lock().unwrap().take_if(|p| p.at == call);
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            // A dropped host endpoint also releases the worker on test failure.
            let _ = pause.release.recv();
        }
    }

    fn finish_control<T>(&self, result: T) -> T {
        self.inner.pause.lock().unwrap().take();
        result
    }

    fn record(&self, call: OpCall) -> Result<(), IrqError> {
        self.inner.calls.lock().unwrap().push(call);
        self.inject(call)
    }

    fn inject(&self, call: OpCall) -> Result<(), IrqError> {
        self.rendezvous(call);
        let mut failures = self.inner.failures.lock().unwrap();
        if failures.front().is_some_and(|(at, _)| *at == call) {
            return Err(failures.pop_front().unwrap().1);
        }
        Ok(())
    }

    fn set_line_enabled(&self, line: usize, cpu: Option<usize>, enabled: bool) {
        self.inner
            .lines
            .lock()
            .unwrap()
            .insert((irq(line), cpu), enabled);
    }

    fn enabled(&self, irq: IrqId, cpu: Option<usize>) -> bool {
        self.inner
            .lines
            .lock()
            .unwrap()
            .get(&(irq, cpu))
            .copied()
            .unwrap_or(true)
    }

    fn calls(&self) -> Vec<OpCall> {
        self.inner.calls.lock().unwrap().clone()
    }

    fn clear_calls(&self) {
        self.inner.calls.lock().unwrap().clear();
    }
}

impl IrqOps for MockOps {
    type LocalIrqState = ();

    fn current_cpu(&self) -> CpuId {
        let cpu = CpuId(self.inner.current_cpu.load(Ordering::SeqCst));
        if self
            .inner
            .migrate_after_lookup
            .swap(false, Ordering::SeqCst)
        {
            self.set_current_cpu(1);
        }
        cpu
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

    fn local_irq_restore(&self, _state: Self::LocalIrqState) {
        // Dispatch a simulated interrupt at the first eligible unlock. Take
        // the hook out before calling it so nested registry calls are safe.
        let hook = self.inner.on_unlock.lock().unwrap().take();
        if let Some(hook) = hook
            && !hook()
        {
            *self.inner.on_unlock.lock().unwrap() = Some(hook);
        }
    }

    fn run_on_cpu_sync(
        &self,
        cpu: CpuId,
        f: unsafe fn(*mut ()),
        arg: *mut (),
    ) -> Result<(), IrqError> {
        if arg.is_null() {
            self.record(OpCall::Synchronize(cpu))?;
        } else {
            self.inject(OpCall::Synchronize(cpu))?;
        }
        self.inner.remote_calls.fetch_add(1, Ordering::SeqCst);
        let old = self.current_cpu();
        self.set_current_cpu(cpu.0);
        // SAFETY: the registry owns the stack request for the duration of this synchronous call.
        unsafe { f(arg) };
        self.set_current_cpu(old.0);
        Ok(())
    }

    fn synchronize_entry(&self, irq: IrqId, cpu: CpuId) -> Result<(), IrqError> {
        self.run_on_cpu_sync(cpu, |_| {}, core::ptr::null_mut())?;
        if *self.inner.pending.lock().unwrap() == Some((irq, cpu)) {
            return Err(IrqError::Busy);
        }
        Ok(())
    }

    fn set_enabled(&self, irq: IrqId, cpu: Option<CpuId>, enabled: bool) -> Result<(), IrqError> {
        // Local registers select the executing CPU, not the requested ID.
        let cpu = cpu.map(|_| self.inner.current_cpu.load(Ordering::SeqCst));
        // A failed enable may already have admitted a hardware interrupt.
        if enabled {
            self.inner.lines.lock().unwrap().insert((irq, cpu), true);
        }
        self.record(OpCall::SetEnabled {
            irq: raw_irq(irq),
            cpu,
            enabled,
        })?;
        self.inner.lines.lock().unwrap().insert((irq, cpu), enabled);
        Ok(())
    }

    fn global_state(&self, irq: IrqId) -> Result<IrqLineState, IrqError> {
        self.record(OpCall::IsEnabled {
            irq: raw_irq(irq),
            cpu: None,
        })?;
        Ok(IrqLineState {
            affinity: self.target(irq),
            enabled: self.enabled(irq, None),
        })
    }

    fn reachable_cpus(&self, irq: IrqId) -> Result<CpuMask, IrqError> {
        self.record(OpCall::Reachable(irq))?;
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
        self.record(OpCall::SetAffinity { irq, affinity })?;
        self.inner.targets.lock().unwrap().insert(irq, affinity);
        Ok(())
    }

    fn is_enabled(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        let raw_irq = raw_irq(irq);
        self.record(OpCall::IsEnabled {
            irq: raw_irq,
            cpu: cpu.map(|cpu| cpu.0),
        })?;
        if self.inner.unsupported_status.load(Ordering::SeqCst) {
            return Err(IrqError::Unsupported);
        }
        Ok(self.enabled(irq, cpu.map(|cpu| cpu.0)))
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
        Ok(self
            .inner
            .pending
            .lock()
            .unwrap()
            .is_some_and(|(line, target)| line == irq && cpu.is_none_or(|cpu| cpu == target)))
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
        self.rendezvous(OpCall::WaitForDispatch);
        thread::yield_now();
    }

    fn relax(&self) {
        thread::yield_now();
    }
}

mod dispatch;
mod handoff;
mod percpu;
mod placement;
mod registration;
mod transaction;
