//! Task-side dispatch of controller-owned shared interrupts.

use alloc::{format, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_hal::irq::{self, IrqError, IrqId, PlatIrqOps, ThreadedIrq};
use ax_lazyinit::OnceLock;
use ax_sync::RawSpinLock;
use ax_task::{sched::CpuSet, thread::TaskError};

use super::FixedIrqWorkerSignal;

/// GIC architectural SPIs are numbered 32 through 1019.
const FIRST_SPI: usize = 32;
const SPI_COUNT: usize = 1020 - FIRST_SPI;
const WORD_BITS: usize = u64::BITS as usize;
const WORDS: usize = SPI_COUNT.div_ceil(WORD_BITS);

type CompleteActivation = fn(usize) -> Result<(), IrqError>;

static WORKERS: OnceLock<Vec<Option<Arc<IrqWorker>>>> = OnceLock::new();

struct IrqWorker {
    work: FixedIrqWorkerSignal,
    pending: RawSpinLock<PendingIrqs>,
    stopping: AtomicBool,
    complete: CompleteActivation,
}

struct AcknowledgedIrq {
    dispatch: ThreadedIrq<'static, PlatIrqOps>,
    token: usize,
}

struct PendingIrqs {
    active: Vec<Option<AcknowledgedIrq>>,
    ready: [u64; WORDS],
}

impl PendingIrqs {
    fn new() -> Self {
        Self {
            active: (0..SPI_COUNT).map(|_| None).collect(),
            ready: [0; WORDS],
        }
    }

    fn take_ready(&mut self) -> Option<(usize, AcknowledgedIrq)> {
        let (word, ready) = self
            .ready
            .iter_mut()
            .enumerate()
            .find(|(_, word)| **word != 0)?;
        let bit = ready.trailing_zeros() as usize;
        *ready &= !(1 << bit);
        let slot = word * WORD_BITS + bit;
        Some((
            slot,
            self.active[slot]
                .take()
                .expect("published IRQ has an activation"),
        ))
    }
}

/// Starts the scheduler-owned deferred dispatcher on every eligible target.
///
/// A controller with separate EOI and deactivate operations supplies the
/// local deactivation primitive. The worker keeps the hardware activation
/// active while the callback runs, so a level cannot storm and an edge stays
/// pending in the controller. An acknowledge is never moved to another CPU.
pub fn start_threaded_irqs(complete: CompleteActivation) -> Result<(), TaskError> {
    WORKERS.get_or_try_init(|| {
        let housekeeping = ax_task::sched::housekeeping_cpu_set()?;
        let mut workers = Vec::with_capacity(housekeeping.topology_len());
        workers.resize_with(housekeeping.topology_len(), || None::<Arc<IrqWorker>>);
        for cpu in housekeeping.iter() {
            let worker = Arc::new(IrqWorker {
                work: FixedIrqWorkerSignal::new(),
                pending: RawSpinLock::new(PendingIrqs::new()),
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
                Ok(task) => task.detach(),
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
        irq::set_threaded_irq_wait(yield_for_dispatch);
        Ok(workers)
    })?;
    Ok(())
}

fn yield_for_dispatch() {
    let _ = ax_task::thread::current::yield_current_cpu();
}

/// Holds one acknowledged SPI until its owner CPU's task runs the handler.
///
/// Success with `false` means no handler owns the source, so the caller still
/// needs to complete it. An error leaves ownership with the caller.
pub fn publish_threaded_spi(irq: IrqId, token: usize) -> Result<bool, IrqError> {
    let raw = irq.hwirq.0 as usize;
    let slot = raw
        .checked_sub(FIRST_SPI)
        .filter(|&slot| slot < SPI_COUNT)
        .ok_or(IrqError::InvalidIrq)?;
    let cpu = ax_hal::percpu::this_cpu_id();
    let worker = WORKERS
        .get()
        .and_then(|workers| workers.get(cpu))
        .and_then(Option::as_ref)
        .ok_or(IrqError::InvalidCpu)?;
    let Some(dispatch) = irq::reserve_threaded_irq(irq) else {
        return Ok(false);
    };
    let mut pending = worker.pending.lock_irqsave();
    if pending.active[slot].is_some() {
        return Err(IrqError::Busy);
    }
    pending.active[slot] = Some(AcknowledgedIrq { dispatch, token });
    pending.ready[slot / WORD_BITS] |= 1 << (slot % WORD_BITS);
    drop(pending);
    worker.work.notify();
    Ok(true)
}

fn run_worker(worker: &IrqWorker) {
    loop {
        if worker.work.wait().is_err() || worker.stopping.load(Ordering::Acquire) {
            return;
        }
        loop {
            let next = worker.pending.lock_irqsave().take_ready();
            let Some((slot, irq)) = next else {
                break;
            };
            let AcknowledgedIrq { dispatch, token } = irq;
            #[cfg(feature = "rt-trace")]
            crate::rt_trace::record(
                crate::rt_trace::Event::ThreadedIrq,
                (slot + FIRST_SPI) as u64,
                0,
            );
            let completion = dispatch.run(|| {
                let _guard = crate::task::sync::IrqSaveGuard::new();
                (worker.complete)(token)
            });
            if let Err((dispatch, error)) = completion {
                // The controller has not released the activation. Preserve
                // the registration generation even after its callback ran.
                worker.pending.lock_irqsave().active[slot] =
                    Some(AcknowledgedIrq { dispatch, token });
                error!(
                    "threaded IRQ {} could not complete: {error}",
                    slot + FIRST_SPI
                );
            }
        }
    }
}
