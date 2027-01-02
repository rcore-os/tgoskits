//! IRQ-backed task input for a HAL-owned console without a runtime UART.

use alloc::{sync::Arc, task::Wake};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    task::Waker,
};

use ax_lazyinit::OnceLock;
use axpoll::{IoEvents, Query, Readiness, Source};

use crate::{
    RuntimeError, RuntimeResult,
    irq::FixedIrqWorkerSignal,
    serial::{
        RxFlag, RxItem,
        spsc::{Consumer as SpscConsumer, Observer, Producer as SpscProducer},
    },
    task::{
        sched::{CpuId, CpuSet},
        sync::{RawSpinLock, WaitQueue},
    },
};

const RAW_RX_CAPACITY: usize = 4_096;

static RAW_INPUT: OnceLock<RuntimeResult<Arc<RawInputRuntime>>> = OnceLock::new();

struct RawInputRuntime {
    observer: Observer<RxItem>,
    available: RawSpinLock<Option<SpscConsumer<RxItem>>>,
    overflow: AtomicBool,
    progress: WaitQueue,
    poll_source: Arc<Source>,
    worker_signal: FixedIrqWorkerSignal,
    irq_handle: OnceLock<ax_irq::IrqHandle>,
}

struct InputWake(Arc<RawInputRuntime>);

impl Wake for InputWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.progress.notify_all();
    }
}

/// Unique task-side consumer for the HAL console's IRQ-backed RX queue.
pub(crate) struct RawConsoleInput {
    consumer: RawSpinLock<Option<SpscConsumer<RxItem>>>,
    runtime: Arc<RawInputRuntime>,
}

pub(crate) fn poll_input(q: &mut Query<'_>) -> IoEvents {
    // A cold queue cannot contain data. Only arm its IRQ for a reader or
    // an observer that can need input, including a later persistent MOD.
    let runtime = if q.is_persistent() || q.interests().contains(IoEvents::IN) {
        RAW_INPUT.call_once(init_raw_input)
    } else if let Some(runtime) = RAW_INPUT.get() {
        runtime
    } else if ax_plat::console::irq_num().is_none() {
        return IoEvents::ERR;
    } else {
        return IoEvents::empty();
    };
    match runtime {
        Ok(runtime) => runtime.poll_ready(q),
        Err(_) => IoEvents::ERR,
    }
}

pub(crate) fn take_input() -> RuntimeResult<RawConsoleInput> {
    let runtime = get_or_initialize_result(&RAW_INPUT, init_raw_input)?.clone();
    let consumer = runtime
        .available
        .lock_irqsave()
        .take()
        .ok_or(RuntimeError::SerialConsoleBusy)?;
    Ok(RawConsoleInput {
        consumer: RawSpinLock::new(Some(consumer)),
        runtime,
    })
}

fn get_or_initialize_result<T, E: Clone>(
    cell: &OnceLock<Result<T, E>>,
    initialize: impl FnOnce() -> Result<T, E>,
) -> Result<&T, E> {
    match cell.call_once(initialize) {
        Ok(value) => Ok(value),
        Err(error) => Err(error.clone()),
    }
}

fn init_raw_input() -> RuntimeResult<Arc<RawInputRuntime>> {
    let irq = ax_plat::console::irq_num().ok_or(RuntimeError::OperationNotSupported)?;
    let owner_cpu = ax_percpu::this_cpu_id();
    let task_cpu =
        u32::try_from(owner_cpu).map_err(|_| RuntimeError::InvalidCpu { cpu: owner_cpu })?;
    let mut affinity = CpuSet::empty(ax_percpu::cpu_num());
    if !affinity.insert(CpuId::new(task_cpu)) {
        return Err(RuntimeError::InvalidCpu { cpu: owner_cpu });
    }
    ax_plat::console::set_input_irq_enabled(false);
    let (mut producer, consumer) = crate::serial::spsc::channel(RAW_RX_CAPACITY);
    let runtime = Arc::new(RawInputRuntime {
        observer: consumer.observer(),
        available: RawSpinLock::new(Some(consumer)),
        overflow: AtomicBool::new(false),
        progress: WaitQueue::new(),
        poll_source: Arc::new(Source::new()),
        worker_signal: FixedIrqWorkerSignal::new(),
        irq_handle: OnceLock::new(),
    });
    let irq_runtime = runtime.clone();
    let request = crate::serial::serial_irq_request(
        ax_irq::IrqRequest::new(move |_| handle_raw_input_irq(&mut producer, &irq_runtime)),
        owner_cpu,
    );
    let handle = match ax_irq::request_irq(irq, request) {
        Ok(handle) => handle,
        Err(error) => {
            // Leave the device source masked: no handler owns this IRQ yet.
            // The cached initialization result makes this failure terminal;
            // no second IRQ owner may be registered over uncertain rollback.
            ax_plat::console::set_input_irq_enabled(false);
            return Err(error.into());
        }
    };
    ax_plat::console::set_input_irq_enabled(true);
    if let Err(error) = ax_irq::enable_irq(handle) {
        ax_plat::console::set_input_irq_enabled(false);
        if let Err(free_error) = ax_irq::retire_irq(handle) {
            warn!("failed to release raw console IRQ after enable failure: {free_error:?}");
        }
        return Err(error.into());
    }
    let worker_runtime = runtime.clone();
    if let Err(error) = crate::thread::builder(alloc::format!("raw-console-{owner_cpu}-rx"))
        .stack_size(crate::thread::default_task_stack_size())
        .affinity(affinity)
        .spawn(move || run_raw_input_worker(worker_runtime))
    {
        ax_plat::console::set_input_irq_enabled(false);
        if let Err(disable_error) = ax_irq::disable_irq(handle) {
            warn!(
                "failed to disable raw console IRQ after worker spawn failure: {disable_error:?}"
            );
        }
        if let Err(free_error) = ax_irq::retire_irq(handle) {
            warn!("failed to release raw console IRQ after worker spawn failure: {free_error:?}");
        }
        return Err(error.into());
    }
    runtime.irq_handle.call_once(|| handle);
    Ok(runtime)
}

fn run_raw_input_worker(runtime: Arc<RawInputRuntime>) -> ! {
    loop {
        runtime
            .worker_signal
            .wait()
            .unwrap_or_else(|error| panic!("raw console IRQ waiter could not quiesce: {error}"));
        runtime.progress.notify_all();
        // The IRQ endpoint publishes queue and overflow state before
        // ringing the fixed worker. Readiness fanout runs here in task context
        // without holding a lock that a registered waker can re-enter.
        runtime.poll_source.notify(IoEvents::IN);
    }
}

fn handle_raw_input_irq(
    producer: &mut SpscProducer<RxItem>,
    runtime: &RawInputRuntime,
) -> ax_irq::IrqReturn {
    let events = ax_plat::console::handle_irq();
    if events.is_empty() {
        return ax_irq::IrqReturn::Unhandled;
    }

    let mut published = false;
    if events.contains(ax_plat::console::ConsoleIrqEvent::OVERRUN) {
        published |= publish_rx_item(producer, runtime, RxItem::Overrun);
    }

    published |= drain_raw_input(producer, runtime, ax_plat::console::read_bytes);

    if published || runtime.overflow.load(Ordering::Acquire) {
        runtime.worker_signal.notify();
    }
    ax_irq::IrqReturn::Handled
}

fn drain_raw_input(
    producer: &mut SpscProducer<RxItem>,
    runtime: &RawInputRuntime,
    mut read: impl FnMut(&mut [u8]) -> usize,
) -> bool {
    let mut published = false;
    let mut bytes = [0u8; 64];
    let mut budget = RAW_RX_CAPACITY;
    while budget != 0 {
        let limit = bytes.len().min(budget);
        let count = read(&mut bytes[..limit]).min(limit);
        for &byte in &bytes[..count] {
            published |= publish_rx_item(
                producer,
                runtime,
                RxItem::Byte {
                    byte,
                    flag: RxFlag::Normal,
                },
            );
        }
        budget -= count;
        if count < limit {
            break;
        }
    }
    published
}

fn publish_rx_item(
    producer: &mut SpscProducer<RxItem>,
    runtime: &RawInputRuntime,
    item: RxItem,
) -> bool {
    if producer.push(item).is_ok() {
        true
    } else {
        runtime.overflow.store(true, Ordering::Release);
        false
    }
}

impl Readiness for RawConsoleInput {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        self.runtime.poll_ready(q)
    }
}

impl Readiness for RawInputRuntime {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(&self.poll_source, IoEvents::IN);
        if self.has_pending() {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }
}

impl RawConsoleInput {
    pub(crate) fn event_waker(&self) -> Waker {
        Waker::from(Arc::new(InputWake(self.runtime.clone())))
    }

    pub(crate) fn wait_readable_until(&self, ready: impl Fn() -> bool) {
        self.runtime
            .progress
            .wait_until(|| ready() || self.runtime.has_pending());
    }

    pub(crate) fn try_read(&self, out: &mut [RxItem]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let mut written = 0;
        if self.runtime.overflow.swap(false, Ordering::AcqRel) {
            out[written] = RxItem::Overrun;
            written += 1;
        }
        if let Some(consumer) = self.consumer.lock_irqsave().as_mut() {
            written += consumer.drain(&mut out[written..]);
        }
        written
    }

    pub(crate) fn wait_readable(&self) {
        self.runtime
            .progress
            .wait_until(|| self.runtime.has_pending());
    }

    pub(crate) fn discard_pending(&self) {
        self.runtime.overflow.store(false, Ordering::Release);
        if let Some(consumer) = self.consumer.lock_irqsave().as_mut() {
            consumer.clear();
        }
    }

    pub(crate) fn poll_source(&self) -> Arc<Source> {
        self.runtime.poll_source.clone()
    }
}

impl RawInputRuntime {
    fn has_pending(&self) -> bool {
        self.overflow.load(Ordering::Acquire) || !self.observer.is_empty()
    }
}

impl Drop for RawConsoleInput {
    fn drop(&mut self) {
        let Some(consumer) = self.consumer.get_mut().take() else {
            return;
        };
        let mut available = self.runtime.available.lock_irqsave();
        debug_assert!(
            available.is_none(),
            "raw console cannot have two RX consumers"
        );
        if available.is_none() {
            *available = Some(consumer);
        }
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn raw_input_initialization_failure_is_terminal() {
        let attempts = AtomicUsize::new(0);
        let cell = OnceLock::new();
        for _ in 0..2 {
            assert_eq!(
                get_or_initialize_result(&cell, || {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    Err::<(), _>(RuntimeError::OperationNotSupported)
                }),
                Err(RuntimeError::OperationNotSupported)
            );
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn raw_irq_queue_preserves_bytes_and_reports_overflow() {
        let (mut producer, consumer) = crate::serial::spsc::channel(1);
        let runtime = Arc::new(RawInputRuntime {
            observer: consumer.observer(),
            available: RawSpinLock::new(None),
            overflow: AtomicBool::new(false),
            progress: WaitQueue::new(),
            poll_source: Arc::new(Source::new()),
            worker_signal: FixedIrqWorkerSignal::new(),
            irq_handle: OnceLock::new(),
        });
        let input = RawConsoleInput {
            consumer: RawSpinLock::new(Some(consumer)),
            runtime: runtime.clone(),
        };
        let retained = RxItem::Byte {
            byte: b'a',
            flag: RxFlag::Normal,
        };
        let dropped = RxItem::Byte {
            byte: b'b',
            flag: RxFlag::Normal,
        };

        assert!(publish_rx_item(&mut producer, &runtime, retained));
        assert!(!publish_rx_item(&mut producer, &runtime, dropped));

        assert_eq!(runtime.readiness(), IoEvents::IN);
        let mut out = [RxItem::default(); 2];
        assert_eq!(input.try_read(&mut out), 2);
        assert_eq!(out, [RxItem::Overrun, retained]);
        assert_eq!(input.try_read(&mut out), 0);
        assert!(runtime.readiness().is_empty());
    }

    #[test]
    fn raw_irq_drain_has_a_fixed_per_interrupt_budget() {
        let source_bytes = RAW_RX_CAPACITY + 64;
        let (mut producer, consumer) = crate::serial::spsc::channel(source_bytes);
        let runtime = RawInputRuntime {
            observer: consumer.observer(),
            available: RawSpinLock::new(None),
            overflow: AtomicBool::new(false),
            progress: WaitQueue::new(),
            poll_source: Arc::new(Source::new()),
            worker_signal: FixedIrqWorkerSignal::new(),
            irq_handle: OnceLock::new(),
        };
        let mut remaining = source_bytes;
        let mut drained = 0;

        drain_raw_input(&mut producer, &runtime, |out| {
            let count = out.len().min(remaining);
            out[..count].fill(b'x');
            remaining -= count;
            drained += count;
            count
        });

        assert_eq!(drained, RAW_RX_CAPACITY);
        assert_eq!(remaining, 64);
    }
}
