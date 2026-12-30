//! Task-side dispatch of controller-owned shared interrupts.

use alloc::{format, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_irq as irq;
use ax_irq::{DeferredActivation, IrqError, IrqId, PlatformIrqDispatch, ThreadedRoute};
use ax_lazyinit::OnceLock;
use ax_sync::RawSpinLock;
use ax_task::{sched::CpuSet, thread::TaskError};

use super::FixedIrqWorkerSignal;

type CompleteActivation = fn(usize) -> Result<(), IrqError>;

static WORKERS: OnceLock<Vec<Option<Arc<IrqWorker>>>> = OnceLock::new();

struct IrqWorker {
    thread: OnceLock<ax_task::thread::ThreadId>,
    work: FixedIrqWorkerSignal,
    stopping: AtomicBool,
    complete: CompleteActivation,
    failed: RawSpinLock<Option<(PlatformIrqDispatch, DeferredActivation)>>,
}

/// Starts the scheduler-owned deferred dispatcher on every eligible target.
///
/// If any configured housekeeping CPU is offline, returns
/// [`TaskError::NotReady`] without publishing a partial table. The caller
/// can retry after online. Each installed worker pins its target thereafter.
///
/// A controller with separate EOI and deactivate operations supplies the
/// local deactivation primitive. The worker keeps the hardware activation
/// active while the callback runs, so a level cannot storm and an edge stays
/// pending in the controller. An acknowledge is never moved to another CPU.
pub fn start_threaded_irqs(complete: CompleteActivation) -> Result<(), TaskError> {
    WORKERS.get_or_try_init(|| {
        let housekeeping = ax_task::sched::complete_housekeeping_set()?;
        let mut workers = Vec::with_capacity(housekeeping.topology_len());
        workers.resize_with(housekeeping.topology_len(), || None::<Arc<IrqWorker>>);
        for cpu in housekeeping.iter() {
            let worker = Arc::new(IrqWorker {
                thread: OnceLock::new(),
                work: FixedIrqWorkerSignal::new(),
                failed: RawSpinLock::new(None),
                stopping: AtomicBool::new(false),
                complete,
            });
            let task = worker.clone();
            let mut affinity = CpuSet::empty(housekeeping.topology_len());
            affinity.insert(cpu);
            match crate::thread::builder(format!("irq-dispatch/{}", cpu.as_u32()))
                .affinity(affinity)
                .spawn(move || run_worker(&task))
            {
                Ok(task) => {
                    worker.thread.call_once(|| task.id());
                    task.detach();
                }
                Err(error) => {
                    for worker in workers.iter().flatten() {
                        worker.stopping.store(true, Ordering::Release);
                        worker.work.notify();
                    }
                    return Err(error);
                }
            }
            workers[cpu.as_usize()] = Some(worker);
        }
        irq::set_threaded_irq_hooks(yield_for_dispatch, in_dispatch_worker);
        Ok(workers)
    })?;
    Ok(())
}

fn in_dispatch_worker() -> bool {
    let Some(workers) = WORKERS.get() else {
        return false;
    };
    let Ok(thread) = ax_task::thread::current::current_thread_id() else {
        return false;
    };
    // Workers are pinned. A preempted worker must not block another task on
    // the same CPU from migrating or freeing its IRQ.
    workers
        .get(ax_percpu::this_cpu_id())
        .and_then(Option::as_ref)
        .is_some_and(|worker| worker.thread.get() == Some(&thread))
}

fn yield_for_dispatch() {
    let _ = ax_task::thread::current::yield_current_cpu();
}

/// Publishes a controller acknowledgement to the matching housekeeping worker.
pub fn publish_deferred_irq(
    irq: IrqId,
    activation: DeferredActivation,
) -> Result<ThreadedRoute<PlatformIrqDispatch>, IrqError> {
    let cpu = ax_percpu::this_cpu_id();
    let workers = WORKERS.get().ok_or(IrqError::InvalidCpu)?;
    let current = workers
        .get(cpu)
        .and_then(Option::as_ref)
        .ok_or(IrqError::InvalidCpu)?;
    if current.stopping.load(Ordering::Acquire) {
        return Err(IrqError::Controller);
    }
    let route = irq::publish_threaded_irq(irq, activation)?;
    if let ThreadedRoute::Queued(owner) = route {
        // A message can already have an owner on another housekeeping CPU
        // during retargeting. The queue retains the first owner.
        workers[owner.0]
            .as_ref()
            .expect("queued IRQ has a housekeeping dispatcher")
            .work
            .notify();
    }
    Ok(route)
}

fn run_worker(worker: &IrqWorker) {
    loop {
        if worker.work.wait().is_err() || worker.stopping.load(Ordering::Acquire) {
            return;
        }
        while let Some((dispatch, activation)) = irq::take_threaded_irq() {
            let id = dispatch.irq();
            #[cfg(feature = "rt-trace")]
            crate::rt_trace::record(
                crate::rt_trace::Event::ThreadedIrq,
                u64::from(id.hwirq.0),
                u64::from(id.domain.0),
            );
            let completion = dispatch.run(|| {
                if let DeferredActivation::Active(token) = activation {
                    let _guard = crate::task::sync::IrqSaveGuard::new();
                    (worker.complete)(token)?;
                }
                Ok::<(), IrqError>(())
            });
            if let Err((dispatch, error)) = completion {
                // Retain both the controller token and registration until
                // the failed CPU dispatcher can be diagnosed.
                worker.stopping.store(true, Ordering::Release);
                *worker.failed.lock_irqsave() = Some((dispatch, activation));
                error!("threaded IRQ {id:?} could not complete: {error}");
                return;
            }
        }
    }
}
