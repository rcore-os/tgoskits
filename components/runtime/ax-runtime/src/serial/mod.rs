//! UART runtime ownership and task-context data service.
//!
//! Each UART has one CPU-affine maintenance task. Sleepable TTY output and
//! non-blocking per-CPU log records use separate bounded queues; only the IRQ
//! endpoint, maintenance task, and emergency endpoint touch UART registers.

mod control;
mod ingress;
mod log_mailbox;
mod ordered_output;
pub(crate) mod spsc;
mod state;
mod worker;

use alloc::{boxed::Box, sync::Arc, task::Wake, vec::Vec};
use core::{
    fmt::{self, Write},
    num::NonZeroU32,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering},
    task::Waker,
};

use ax_driver::serial::SerialDevice;
pub use ax_driver::serial::SerialDeviceInfo;
use ax_lazyinit::OnceLock;
use ax_sync::{Mutex as SleepMutex, MutexGuard as SleepMutexGuard};
use axpoll::{IoEvents, Query, Readiness, Source};
use rdif_serial::UartRegisterGate;
pub use rdif_serial::{Config, ConfigError, DataBits, Parity, RxFlag, StopBits};

pub(crate) use self::log_mailbox::{LogRecord, LogRecordKind};
use self::{
    control::{ControlOp, ControlQueue},
    ingress::TxIngress,
    log_mailbox::{LogMailbox, LogRecordMeta},
    ordered_output::OrderedOutput,
    spsc::{Consumer as SpscConsumer, Producer as SpscProducer},
    state::{SerialIrqLatch, SerialStatsAtomic},
    worker::SerialWorker,
};
use crate::{
    RuntimeError, RuntimeResult,
    irq::FixedIrqWorkerSignal,
    task::{
        sched::{CpuId, CpuSet, FairMode, Nice, SchedulePolicy},
        sync::{Mutex, RawSpinLock, WaitQueue},
    },
};

const NO_ACTIVE_CONSOLE: usize = usize::MAX;
#[cfg(feature = "fault-injection")]
const DEFERRED_TEST_RECORD: &str = "SERIAL_DEFERRED_MAILBOX_RECORD";
const IRQ_RX_CAPACITY: usize = 16_384;
const SUBSCRIPTION_RX_CAPACITY: usize = 4_096;
// A subscriber can be unable to run while all secondary CPUs publish their
// startup records. Keep enough whole-record slots for the bounded SMP burst so
// activating a console owner does not immediately lose diagnostics.
const LOG_SUBSCRIPTION_CAPACITY: usize = 128;
const SERIAL_WORKER_NICE: Nice = match Nice::new(-20) {
    Ok(nice) => nice,
    Err(_) => panic!("Linux console worker priority must be valid"),
};

const fn serial_worker_policy() -> SchedulePolicy {
    // Linux keeps threaded console printers in SCHED_NORMAL at nice -20 so
    // they run promptly with a generous Fair budget without becoming RT work.
    SchedulePolicy::fair(SERIAL_WORKER_NICE, FairMode::Normal)
}

static SERIAL_RUNTIMES: OnceLock<Box<[SerialRuntimeHandle]>> = OnceLock::new();
static LOG_MAILBOX: OnceLock<Arc<LogMailbox>> = OnceLock::new();
// A committed owner survives an ordinary stop so the same worker may restart.
static ACTIVE_CONSOLE: AtomicUsize = AtomicUsize::new(NO_ACTIVE_CONSOLE);

const RUNTIME_DORMANT: u8 = 0;
const RUNTIME_STARTED: u8 = 1;
const RUNTIME_FAILED_CLOSED: u8 = 2;

struct RuntimeLifecycle(AtomicU8);

impl RuntimeLifecycle {
    const fn new() -> Self {
        Self(AtomicU8::new(RUNTIME_DORMANT))
    }

    fn started(&self) -> bool {
        self.0.load(Ordering::Acquire) == RUNTIME_STARTED
    }

    fn is_available(&self) -> bool {
        self.0.load(Ordering::Acquire) != RUNTIME_FAILED_CLOSED
    }

    fn ensure_available(&self) -> RuntimeResult {
        self.is_available()
            .then_some(())
            .ok_or(RuntimeError::ConsoleFailedClosed)
    }

    fn ensure_started(&self) -> RuntimeResult {
        match self.0.load(Ordering::Acquire) {
            RUNTIME_STARTED => Ok(()),
            RUNTIME_FAILED_CLOSED => Err(RuntimeError::ConsoleFailedClosed),
            RUNTIME_DORMANT => Err(RuntimeError::SerialNotStarted),
            _ => unreachable!(),
        }
    }

    fn set_started(&self, started: bool) {
        let next = if started {
            RUNTIME_STARTED
        } else {
            RUNTIME_DORMANT
        };
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state != RUNTIME_FAILED_CLOSED).then_some(next)
            });
    }

    fn fail_closed(&self) {
        self.0.store(RUNTIME_FAILED_CLOSED, Ordering::Release);
    }
}

/// One raw UART receive item delivered without line-discipline processing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxItem {
    /// A received byte accompanied by its hardware line-status flag.
    Byte {
        /// The received byte.
        byte: u8,
        /// Line-status classification: normal, break, parity, or framing.
        flag: RxFlag,
    },
    /// Marker indicating that one or more receive samples were lost to
    /// receiver overrun.
    Overrun,
}

impl Default for RxItem {
    fn default() -> Self {
        Self::Byte {
            byte: 0,
            flag: RxFlag::Normal,
        }
    }
}

struct RuntimeIrqBridge {
    latch: SerialIrqLatch,
    rx_overflow: AtomicBool,
    register_retry: AtomicBool,
    #[cfg(feature = "fault-injection")]
    retry_rx_byte: AtomicU32,
    worker_signal: FixedIrqWorkerSignal,
}

impl RuntimeIrqBridge {
    const fn new() -> Self {
        Self {
            latch: SerialIrqLatch::new(),
            rx_overflow: AtomicBool::new(false),
            register_retry: AtomicBool::new(false),
            #[cfg(feature = "fault-injection")]
            retry_rx_byte: AtomicU32::new(u32::MAX),
            worker_signal: FixedIrqWorkerSignal::new(),
        }
    }

    fn notify(&self) {
        self.worker_signal.notify();
    }

    fn take_register_retry(&self) -> bool {
        self.register_retry.swap(false, Ordering::AcqRel)
    }

    fn wait(&self, diagnostic_fallback: bool) -> bool {
        // This timer is armed by the CPU-affine owner before sleeping. A
        // producer cannot safely request it after an IPI transport failure.
        // Only the active diagnostic console needs a one-second fallback;
        // other ports keep their ordinary interrupt-only sleep.
        let result = if diagnostic_fallback {
            self.worker_signal
                .wait_timeout(core::time::Duration::from_secs(1))
        } else {
            self.worker_signal.wait().map(|()| false)
        };
        result.unwrap_or_else(|error| panic!("serial IRQ waiter could not quiesce: {error}"))
    }
}

// Only a successfully spawned worker may take permanent ownership.
struct PendingIrqRegistration(ax_irq::IrqHandle);

impl PendingIrqRegistration {
    fn rollback(self) -> RuntimeResult {
        ax_irq::retire_irq(self.0)?;
        Ok(())
    }
}

fn try_enter_irq_registers<'a, E: ?Sized>(
    gate: &'a UartRegisterGate<E>,
    bridge: &RuntimeIrqBridge,
) -> Option<rdif_serial::UartRegisterGuard<'a, E>> {
    let guard = gate.try_enter();
    if guard.is_none() {
        // Emergency TX masks every device source before touching the FIFO, so a
        // level-triggered line cannot continuously reassert while the IRQ
        // endpoint defers register access. Publish the retry before waking the
        // fixed worker; it polls status and restores normal source ownership
        // after the bounded emergency transaction releases the gate.
        bridge.register_retry.store(true, Ordering::Release);
        bridge.notify();
    }
    guard
}

struct RuntimeShared {
    index: usize,
    info: SerialDeviceInfo,
    owner_cpu: usize,
    #[cfg(feature = "fault-injection")]
    deferred_test_consumed: AtomicU8,
    polling: bool,
    port: RawSpinLock<Box<dyn rdif_serial::UartPort>>,
    register_gate: Arc<rdif_serial::UartRegisterGate<dyn rdif_serial::UartEmergencyTx>>,
    ingress: TxIngress,
    log_mailbox: Arc<LogMailbox>,
    rx_observer: spsc::Observer<RxItem>,
    rx_subscription: RawSpinLock<Option<SpscConsumer<RxItem>>>,
    log_subscription_gate: RawSpinLock<OrderedOutput>,
    log_subscription_active: AtomicBool,
    log_subscription_dropped_records: AtomicUsize,
    log_subscription_dropped_bytes: AtomicUsize,
    control: ControlQueue,
    bridge: Arc<RuntimeIrqBridge>,
    stats: Arc<SerialStatsAtomic>,
    rx_source: Arc<Source>,
    tx_source: Arc<Source>,
    rx_progress: WaitQueue,
    console_progress: WaitQueue,
    tx_progress: WaitQueue,
    tty_output_lock: SleepMutex<()>,
    tty_output_contended: AtomicBool,
    log_barriers: AtomicUsize,
    lifecycle: RuntimeLifecycle,
    faulted: AtomicBool,
    startup_baudrate: AtomicU32,
    irq_handle: OnceLock<ax_irq::IrqHandle>,
    #[cfg(test)]
    irq_disable_busy: AtomicBool,
}

struct ConsoleWake(Arc<RuntimeShared>);

impl Wake for ConsoleWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.console_progress.notify_all();
    }
}

impl RuntimeShared {
    fn record_subscription_drop(&self, bytes: usize) {
        self.log_subscription_dropped_records
            .fetch_add(1, Ordering::Relaxed);
        self.log_subscription_dropped_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    fn publish_log(
        &self,
        cpu: usize,
        meta: LogRecordMeta,
        args: fmt::Arguments<'_>,
    ) -> log_mailbox::PublishOutcome {
        // Format before acquiring the gate: formatting can itself log.
        let Ok(record) = LogRecord::format(cpu, 0, meta, args) else {
            return log_mailbox::PublishOutcome::dropped(0);
        };
        let mut route = self.log_subscription_gate.lock_irqsave();
        if self.log_subscription_active.load(Ordering::Acquire) {
            self.stats.observe_log_record(
                record.cpu_id(),
                record.timestamp_nanos(),
                record.task_id().is_some(),
                record.kind() == LogRecordKind::Log,
                record.is_truncated(),
            );
            match route.push(record) {
                Ok(()) => log_mailbox::PublishOutcome::queued(&record),
                Err(bytes) => {
                    self.record_subscription_drop(bytes);
                    log_mailbox::PublishOutcome::dropped(bytes)
                }
            }
        } else {
            self.log_mailbox.publish_formatted(cpu, record)
        }
    }

    /// Runs one task-context register transaction with local IRQ delivery
    /// excluded and all cross-CPU aliases serialized by the UART gate.
    fn with_port<R>(&self, access: impl FnOnce(&mut dyn rdif_serial::UartPort) -> R) -> Option<R> {
        let mut port = self.port.lock_irqsave();
        let _register_access = loop {
            if self.register_gate.emergency_active() {
                return None;
            }
            if let Some(access) = self.register_gate.try_enter() {
                break access;
            }
            core::hint::spin_loop();
        };
        Some(access(&mut **port))
    }

    fn started(&self) -> bool {
        self.lifecycle.started()
    }

    fn ensure_started(&self) -> RuntimeResult {
        self.lifecycle.ensure_started()
    }

    fn set_started(&self, started: bool) {
        self.lifecycle.set_started(started);
        if !started {
            self.rx_progress.notify_all();
            self.console_progress.notify_all();
            self.tx_progress.notify_all();
        }
    }

    fn fail_closed(&self) {
        self.faulted.store(true, Ordering::Release);
        self.lifecycle.fail_closed();
        // Emergency ownership must still be claimed if the route is busy.
        let _ = self.disable_irq();
        // `FailedClosed` is not merely an API state. Terminally claim the
        // register gate so a final in-flight worker or IRQ transaction cannot
        // hand the UART back to a normal endpoint afterward. The lifecycle
        // publication and disabled IRQ prevent new contenders; an existing
        // bounded register transaction is allowed to finish.
        while !self.register_gate.emergency_active() {
            if let Some(access) = self.register_gate.try_begin_emergency() {
                drop(access);
                break;
            }
            core::hint::spin_loop();
        }
        self.ingress.stop_and_discard();
        self.rx_progress.notify_all();
        self.console_progress.notify_all();
        self.tx_progress.notify_all();
        self.rx_source.notify_all(IoEvents::ERR | IoEvents::HUP);
        self.tx_source
            .notify_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
    }

    fn publish_tx_space(&self) {
        self.tx_progress.notify_all();
        self.tx_source.notify(IoEvents::OUT);
    }

    fn enable_irq(&self) -> RuntimeResult {
        let Some(handle) = self.irq_handle.get().copied() else {
            return Ok(());
        };
        ax_irq::enable_irq(handle).map_err(|error| {
            warn!(
                "failed to enable serial IRQ for {}: {error:?}",
                self.info.name
            );
            RuntimeError::from(error)
        })
    }

    fn disable_irq(&self) -> RuntimeResult {
        #[cfg(test)]
        if self.irq_disable_busy.load(Ordering::Relaxed) {
            return Err(ax_irq::IrqError::Busy.into());
        }
        let Some(handle) = self.irq_handle.get().copied() else {
            return Ok(());
        };
        ax_irq::disable_irq(handle).map_err(|error| {
            warn!(
                "failed to disable serial IRQ for {}: {error:?}",
                self.info.name
            );
            RuntimeError::from(error)
        })
    }
}

/// Cloneable OS-facing façade for one UART runtime.
#[derive(Clone)]
pub struct SerialRuntimeHandle {
    shared: Arc<RuntimeShared>,
}

impl SerialRuntimeHandle {
    /// Returns the baud rate recorded at the most recent successful start or adoption, if known.
    pub fn startup_baudrate(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.shared.startup_baudrate.load(Ordering::Acquire))
    }

    /// Returns the number of hardware IRQ callbacks that serviced this UART.
    pub fn handled_irq_count(&self) -> u64 {
        self.shared.stats.handled_irq_count()
    }

    /// Returns the number of hardware IRQ callbacks reporting an RX source.
    pub fn rx_irq_count(&self) -> u64 {
        self.shared.stats.rx_irq_count()
    }

    /// Takes the last byte read directly from the UART while servicing
    /// a register-gate miss. A TX retry alone never publishes a byte.
    #[cfg(feature = "fault-injection")]
    #[doc(hidden)]
    pub fn take_retry_rx_byte_for_test(&self) -> Option<u8> {
        self.shared
            .bridge
            .retry_rx_byte
            .swap(u32::MAX, Ordering::AcqRel)
            .try_into()
            .ok()
    }

    /// Returns the registered IRQ identity without reconfiguring firmware
    /// routing. Polling-only ports have no registration.
    pub fn irq_id(&self) -> Option<ax_irq::IrqId> {
        self.shared.irq_handle.get().map(|handle| handle.irq())
    }

    /// Pins hardware delivery to one CPU, or restores the worker preference
    /// with None. The worker, its mailbox and its register gate never move.
    /// A successful migration drains the previous IRQ producer first.
    pub fn set_irq_cpu(&self, cpu: Option<ax_irq::CpuId>) -> Result<(), ax_irq::IrqError> {
        use ax_irq::{CpuId, IrqError, IrqPlacement, set_affinity};

        let handle = self
            .shared
            .irq_handle
            .get()
            .copied()
            .ok_or(IrqError::Unsupported)?;
        let policy = cpu.map_or(
            IrqPlacement::Prefer(CpuId(self.shared.owner_cpu)),
            IrqPlacement::Fixed,
        );
        set_affinity(handle, policy)
    }

    /// Returns immutable discovery metadata for this UART.
    pub fn info(&self) -> &SerialDeviceInfo {
        &self.shared.info
    }

    /// Injects a diagnostic only after the real worker is blocked with an
    /// attached IRQ waiter. No normal log/doorbell wake is generated.
    #[cfg(feature = "fault-injection")]
    pub fn publish_deferred_when_blocked_for_test(&self) -> Option<bool> {
        if ACTIVE_CONSOLE.load(Ordering::Acquire) != self.shared.index
            || self.shared.log_subscription_active.load(Ordering::Acquire)
            || !self.shared.bridge.worker_signal.is_blocked_for_test()
        {
            return None;
        }
        self.shared
            .deferred_test_consumed
            .store(0, Ordering::Release);
        try_publish_deferred_record(
            ax_log::RecordMeta::log(),
            format_args!("{DEFERRED_TEST_RECORD}"),
        )
        .map(|status| matches!(status, ax_log::PublishStatus::Published))
    }

    /// Checks whether all already-published logs have left the mailbox. After
    /// this becomes true, task_output().wait_idle() can drain the current log
    /// and UART before the test enters its no-notification observation window.
    #[cfg(feature = "fault-injection")]
    pub fn log_mailbox_empty_for_test(&self) -> bool {
        !self.shared.log_mailbox.has_pending_for(self.shared.index)
    }

    /// Reports the real mailbox consumer's wake source: None before extraction,
    /// Some(true) after a timeout, or Some(false) after another wake source.
    #[cfg(feature = "fault-injection")]
    pub fn deferred_record_consumed_after_timeout_for_test(&self) -> Option<bool> {
        match self.shared.deferred_test_consumed.load(Ordering::Acquire) {
            0 => None,
            1 => Some(false),
            _ => Some(true),
        }
    }

    pub(crate) fn poll_input(&self, q: &mut Query<'_>) -> IoEvents {
        self.shared.poll_input(q)
    }

    /// Leases the only RX subscription.
    ///
    /// Dropping the subscription returns the consumer to this runtime so a
    /// failed owner initialization does not permanently consume the RX path.
    pub fn take_rx_subscription(&self) -> Option<SerialRxSubscription> {
        self.shared.lifecycle.ensure_available().ok()?;
        let consumer = self.shared.rx_subscription.lock_irqsave().take()?;
        Some(SerialRxSubscription {
            consumer: Mutex::new(Some(consumer)),
            shared: self.shared.clone(),
        })
    }

    pub(crate) fn take_log_subscription(&self) -> Option<SerialLogSubscription> {
        self.shared.lifecycle.ensure_available().ok()?;
        let mut reader = self.shared.log_mailbox.reader();
        let mut route = self.shared.log_subscription_gate.lock_irqsave();
        if self.shared.log_subscription_active.load(Ordering::Acquire) {
            return None;
        }
        route.clear();
        self.shared
            .log_subscription_dropped_records
            .store(0, Ordering::Release);
        self.shared
            .log_subscription_dropped_bytes
            .store(0, Ordering::Release);
        // The publication gate excludes both ordinary log publishers and the
        // UART worker. Transfer the old mailbox prefix before switching routes.
        while let Some(record) = reader.take(self.shared.index) {
            if let Err(bytes) = route.push(record.record) {
                self.shared.record_subscription_drop(bytes);
            }
        }
        self.shared
            .log_subscription_active
            .store(true, Ordering::Release);
        Some(SerialLogSubscription {
            shared: self.shared.clone(),
        })
    }

    /// Returns a cloneable task-context output capability for this UART.
    ///
    /// This per-port API is used by operating systems that expose non-console
    /// serial devices. Physical-console consumers should use
    /// [`crate::console::output`] so raw-HAL fallback and failed-closed state
    /// remain hidden behind the console boundary.
    pub fn task_output(&self) -> SerialTaskOutput {
        SerialTaskOutput {
            shared: self.shared.clone(),
        }
    }

    /// Starts the UART with `config`, or succeeds without reconfiguring it if
    /// it is already running.
    ///
    /// This task-context call waits for the UART worker. It fails if the
    /// runtime has failed closed, the port is reserved by the early console
    /// owner, or starting the port with `config` fails.
    pub fn start(&self, config: Config) -> RuntimeResult {
        self.shared.lifecycle.ensure_available()?;
        self.shared
            .control
            .submit(ControlOp::Start(config), || self.shared.bridge.notify())
    }

    /// Stops the UART, disables its IRQ, and discards queued transmit work and
    /// worker-pending receive samples.
    ///
    /// If disabling the action fails, the UART still stops. A subsequent
    /// shutdown retries only the unfinished disable. Otherwise stopping a
    /// dormant runtime succeeds as a no-op.
    /// The runtime remains reusable for a later [`Self::start`] unless it has
    /// permanently failed closed.
    pub fn shutdown(&self) -> RuntimeResult {
        self.shared
            .control
            .submit(ControlOp::Shutdown, || self.shared.bridge.notify())
    }

    /// Applies a new configuration to the running UART.
    ///
    /// The operation pauses new log extraction, waits for any in-progress
    /// record to finish, and then reconfigures the port. It fails if the port
    /// is not running or the driver rejects the requested settings.
    pub fn set_config(&self, config: Config) -> RuntimeResult {
        self.output_barrier()?.set_config(config)
    }

    /// Pauses extraction of new log records until the returned guard drops.
    pub(crate) fn output_barrier(&self) -> RuntimeResult<SerialOutputBarrier> {
        self.shared.ensure_started()?;
        Ok(SerialOutputBarrier::new(self.shared.clone()))
    }

    /// Blocks new early-console register access before runtime configuration.
    pub(crate) fn begin_console_handoff(&self) -> RuntimeResult {
        ax_plat::console::begin_runtime_handoff()?;
        Ok(())
    }

    /// Adopts the already-running firmware console while the platform path is
    /// in `Preparing`.
    ///
    /// The worker preserves the firmware line/FIFO configuration and only
    /// masks device-local sources before enabling its registered IRQ action.
    /// The console coordinator owns the surrounding handoff transaction and
    /// closes the early path if this operation fails.
    pub(crate) fn adopt_prepared_console(&self) -> RuntimeResult {
        self.shared
            .control
            .submit(ControlOp::AdoptFirmwareConsole, || {
                self.shared.bridge.notify()
            })
    }

    /// Permanently rejects task, IRQ-consumer, and per-port use after a
    /// selected console handoff becomes untrustworthy or terminal boot handoff
    /// reserves its emergency endpoint before entering the next kernel.
    pub(crate) fn fail_console_closed(&self) {
        self.shared.fail_closed();
    }

    /// Publishes runtime log routing and completes the platform handoff.
    pub(crate) fn commit_console_handoff(&self) -> RuntimeResult {
        self.shared.ensure_started()?;
        // Reserve log routing before publishing either console-owner state.
        // Once the platform transition is committed there is no safe early
        // owner to roll back to, so every remaining operation must be
        // infallible.
        if !self.shared.log_mailbox.claim(self.shared.index) {
            let _ = self.shutdown();
            return Err(RuntimeError::SerialConsoleBusy);
        }
        if ACTIVE_CONSOLE
            .compare_exchange(
                NO_ACTIVE_CONSOLE,
                self.shared.index,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            self.shared.log_mailbox.release(self.shared.index);
            let _ = self.shutdown();
            return Err(RuntimeError::SerialConsoleBusy);
        }
        if let Err(error) = ax_plat::console::commit_runtime_handoff() {
            let _ = ACTIVE_CONSOLE.compare_exchange(
                self.shared.index,
                NO_ACTIVE_CONSOLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            self.shared.log_mailbox.release(self.shared.index);
            let _ = self.shutdown();
            return Err(error.into());
        }
        self.shared.bridge.notify();
        Ok(())
    }
}

/// Cloneable, bounded MPSC submission façade. It never accesses UART registers.
#[derive(Clone)]
pub(crate) struct SerialTxSender {
    shared: Arc<RuntimeShared>,
}

impl SerialTxSender {
    pub fn try_write(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.shared.ensure_started()?;
        let accepted = self
            .shared
            .ingress
            .try_write(bytes, || self.shared.bridge.notify());
        if accepted == 0 {
            Err(RuntimeError::WouldBlock)
        } else {
            Ok(accepted)
        }
    }

    pub fn wait_writable(&self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared
            .tx_progress
            .wait_until(|| self.shared.ingress.write_room() > 0 || !self.shared.started());
        self.shared
            .started()
            .then_some(())
            .ok_or(RuntimeError::SerialNotStarted)
    }

    /// Writes every raw byte, sleeping only when the bounded TX ring is full.
    pub fn write_all(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        self.write_all_with(bytes, |shared, remaining| {
            shared
                .ingress
                .try_write(remaining, || shared.bridge.notify())
        })
    }

    /// Writes every text byte, sleeping when the bounded TX ring is full.
    ///
    /// This task-context operation expands line feeds to CRLF. Hard-IRQ,
    /// logging, and panic paths must use their dedicated non-blocking
    /// endpoints instead.
    pub fn write_text_all(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        self.write_all_with(bytes, |shared, remaining| {
            shared
                .ingress
                .try_write_text(remaining, || shared.bridge.notify())
        })
    }

    fn write_all_with(
        &self,
        bytes: &[u8],
        submit: impl Fn(&RuntimeShared, &[u8]) -> usize,
    ) -> RuntimeResult<usize> {
        let mut written = 0;
        while written < bytes.len() {
            self.shared.ensure_started()?;
            let accepted = submit(&self.shared, &bytes[written..]);
            if accepted == 0 {
                self.wait_writable()?;
            } else {
                written += accepted;
            }
        }
        Ok(written)
    }
}

/// Sleepable TTY/configuration transaction which excludes new log extraction.
pub(crate) struct SerialOutputBarrier {
    shared: Arc<RuntimeShared>,
}

impl SerialOutputBarrier {
    fn new(shared: Arc<RuntimeShared>) -> Self {
        shared.log_barriers.fetch_add(1, Ordering::AcqRel);
        shared.bridge.notify();
        Self { shared }
    }

    /// Waits for queued TTY bytes, the current log record, and UART hardware
    /// to become idle. New log records remain paused after this method returns.
    pub fn wait_idle(&self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared
            .control
            .submit_drain(|| self.shared.bridge.notify())
    }

    /// Applies configuration before allowing worker log extraction to resume.
    pub fn set_config(&self, config: Config) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared
            .control
            .submit(ControlOp::SetConfig(config), || self.shared.bridge.notify())
    }
}

impl Drop for SerialOutputBarrier {
    fn drop(&mut self) {
        self.shared.log_barriers.fetch_sub(1, Ordering::AcqRel);
        self.shared.bridge.notify();
    }
}

/// The unique RX consumer for one UART runtime.
pub struct SerialRxSubscription {
    consumer: Mutex<Option<SpscConsumer<RxItem>>>,
    shared: Arc<RuntimeShared>,
}

/// Internal complete-record consumer re-exported through `crate::console`.
pub(crate) struct SerialLogSubscription {
    shared: Arc<RuntimeShared>,
}

impl SerialLogSubscription {
    pub(crate) fn event_waker(&self) -> Waker {
        Waker::from(Arc::new(ConsoleWake(self.shared.clone())))
    }

    pub(crate) fn wait_readable_until(&self, ready: impl Fn() -> bool) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared.console_progress.wait_until(|| {
            ready()
                || self.has_pending()
                || !self.shared.log_subscription_active.load(Ordering::Acquire)
                || !self.shared.started()
        });
        self.shared.ensure_started()?;
        if !self.shared.log_subscription_active.load(Ordering::Acquire) {
            return Err(RuntimeError::SerialNotStarted);
        }
        Ok(())
    }

    pub(crate) fn try_read(&self) -> Option<LogRecord> {
        self.shared.log_subscription_gate.lock_irqsave().pop()
    }

    pub(crate) fn write_output(&self, tag: u128, bytes: &[u8]) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared
            .log_subscription_gate
            .lock_irqsave()
            .write(tag, bytes)
            .map_err(|_| RuntimeError::WouldBlock)?;
        self.shared.bridge.notify();
        Ok(())
    }

    pub(crate) fn dropped(&self) -> (usize, usize) {
        (
            self.shared
                .log_subscription_dropped_records
                .swap(0, Ordering::AcqRel),
            self.shared
                .log_subscription_dropped_bytes
                .swap(0, Ordering::AcqRel),
        )
    }

    pub(crate) fn wait_readable(&self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared.console_progress.wait_until(|| {
            self.has_pending()
                || !self.shared.log_subscription_active.load(Ordering::Acquire)
                || !self.shared.started()
        });
        self.has_pending()
            .then_some(())
            .ok_or(RuntimeError::SerialNotStarted)
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.shared
            .log_subscription_dropped_records
            .load(Ordering::Acquire)
            != 0
            || !self.shared.log_subscription_gate.lock_irqsave().is_empty()
    }
}

impl Drop for SerialLogSubscription {
    fn drop(&mut self) {
        let mut route = self.shared.log_subscription_gate.lock_irqsave();
        self.shared
            .log_subscription_active
            .store(false, Ordering::Release);
        route.clear();
        drop(route);
        self.shared.console_progress.notify_all();
        self.shared.bridge.notify();
    }
}

const SERIAL_TX_WINDOW_BYTES: usize = 4 * ingress::TX_FRAME_BYTES;

/// Bounded non-allocating transmit window staged inside [`SerialTaskOutput`]'s
/// producer synchronization domain and committed atomically to [`TxIngress`].
pub struct SerialTxWindow {
    buf: [u8; SERIAL_TX_WINDOW_BYTES],
    cap: usize,
    len: usize,
}

impl SerialTxWindow {
    fn new(cap: usize) -> Self {
        Self {
            buf: [0; SERIAL_TX_WINDOW_BYTES],
            cap: cap.min(SERIAL_TX_WINDOW_BYTES),
            len: 0,
        }
    }

    /// Remaining byte capacity guaranteed to commit atomically on window exit.
    pub fn room(&self) -> usize {
        self.cap - self.len
    }

    /// Appends `bytes` within [`Self::room`].
    ///
    /// # Panics
    /// Panics if `bytes.len() > self.room()`.
    pub fn append_exact(&mut self, bytes: &[u8]) {
        assert!(
            bytes.len() <= self.room(),
            "SerialTxWindow::append_exact exceeded reserved room"
        );
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

struct TtyOutputGuard<'a> {
    shared: &'a RuntimeShared,
    guard: Option<SleepMutexGuard<'a, ()>>,
    always_wake: bool,
}

impl Drop for TtyOutputGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        // Full fence pairs with `try_lock_tty_output` and `write_room` so
        // releasing `tty_output_lock` cannot be reordered past consuming
        // `tty_output_contended` on weak-memory architectures.
        core::sync::atomic::fence(Ordering::SeqCst);
        let wake = self.always_wake
            || self
                .shared
                .tty_output_contended
                .swap(false, Ordering::AcqRel);
        if wake && self.shared.ingress.write_room() > 0 {
            // `tty_output_lock` has been released and queue room is visible
            // before waking task-context TX waiters.
            self.shared.tx_source.notify(IoEvents::OUT);
        }
    }
}

/// Cloneable task-context output capability for one runtime UART.
#[derive(Clone)]
pub struct SerialTaskOutput {
    shared: Arc<RuntimeShared>,
}

impl Readiness for SerialTaskOutput {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(
            &self.shared.tx_source,
            IoEvents::OUT | IoEvents::ERR | IoEvents::HUP,
        );
        if !self.shared.started() {
            IoEvents::ERR | IoEvents::HUP
        } else if self.shared.ingress.write_room() > 0 {
            IoEvents::OUT
        } else {
            IoEvents::empty()
        }
    }
}

impl SerialTaskOutput {
    fn lock_tty_output(&self) -> TtyOutputGuard<'_> {
        let guard = self.shared.tty_output_lock.lock();
        TtyOutputGuard {
            shared: &self.shared,
            guard: Some(guard),
            always_wake: true,
        }
    }

    fn try_lock_tty_output(&self) -> Option<TtyOutputGuard<'_>> {
        if let Some(guard) = self.shared.tty_output_lock.try_lock() {
            return Some(TtyOutputGuard {
                shared: &self.shared,
                guard: Some(guard),
                always_wake: false,
            });
        }
        // Publish contention and fence before a final retry so a holder
        // releasing `tty_output_lock` concurrently cannot miss waking
        // `tx_source`.
        self.shared
            .tty_output_contended
            .store(true, Ordering::Release);
        core::sync::atomic::fence(Ordering::SeqCst);
        self.shared
            .tty_output_lock
            .try_lock()
            .map(|guard| TtyOutputGuard {
                shared: &self.shared,
                guard: Some(guard),
                always_wake: false,
            })
    }

    /// Returns whether this UART runtime has faulted or failed closed.
    pub fn is_faulted(&self) -> bool {
        self.shared.faulted.load(Ordering::Acquire) || !self.shared.lifecycle.is_available()
    }

    /// Returns an advisory snapshot of immediately available transmit capacity
    /// in bytes (`0` while stopped, faulted, or while another task owns the
    /// exclusive output lock).
    pub fn write_room(&self) -> usize {
        if !self.shared.started() {
            return 0;
        }
        if self.shared.tty_output_lock.is_locked() {
            // Follow the same contention-publication protocol as
            // `try_lock_tty_output` so pure POLLOUT observers cannot sleep
            // indefinitely after a `try_lock` guard drops, without clearing
            // another waiter's contention flag.
            self.shared
                .tty_output_contended
                .store(true, Ordering::Release);
            core::sync::atomic::fence(Ordering::SeqCst);
            if self.shared.tty_output_lock.is_locked() {
                return 0;
            }
        }
        self.shared.ingress.write_room()
    }

    /// Runs `f` with a bounded non-allocating [`SerialTxWindow`] inside the
    /// producer synchronization domain and atomically commits any appended
    /// bytes into [`TxIngress`].
    ///
    /// - Validates port liveness first, so zero-length probes still observe
    ///   stopped / failed-closed faults without waiting.
    /// - If another task holds `tty_output_lock` (e.g. `reconfigure`,
    ///   `wait_idle`, or shared console output), exposes a zero-capacity window
    ///   and arms a wake on lock release so callers can cleanly back off with
    ///   `WouldBlock` while empty probes still succeed.
    /// - Never splits an appended payload across partial ring reservations.
    pub fn try_with_tx_window<R>(
        &self,
        f: impl FnOnce(&mut SerialTxWindow) -> R,
    ) -> RuntimeResult<R> {
        if self.is_faulted() {
            return Err(RuntimeError::ConsoleFailedClosed);
        }
        self.shared.ensure_started()?;
        let guard = self.try_lock_tty_output();
        let cap = if guard.is_some() {
            self.shared.ingress.write_room().min(SERIAL_TX_WINDOW_BYTES)
        } else {
            0
        };
        let mut window = SerialTxWindow::new(cap);
        let result = f(&mut window);
        if !window.as_slice().is_empty()
            && !self
                .shared
                .ingress
                .try_write_exact(window.as_slice(), || self.shared.bridge.notify())
        {
            if self.is_faulted() {
                return Err(RuntimeError::ConsoleFailedClosed);
            }
            self.shared.ensure_started()?;
            return Err(RuntimeError::WouldBlock);
        }
        Ok(result)
    }

    /// Attempts to submit raw bytes without blocking.
    ///
    /// Returns the number of bytes accepted, which may be less than
    /// `bytes.len()`, or `WouldBlock` if the output lock or bounded queue has
    /// no capacity. No CR/LF translation is performed. Returns an error if the
    /// runtime has stopped or failed closed.
    pub fn try_write(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        let Some(_output) = self.try_lock_tty_output() else {
            return Err(RuntimeError::WouldBlock);
        };
        SerialTxSender {
            shared: self.shared.clone(),
        }
        .try_write(bytes)
    }

    /// Writes every raw byte without CR/LF translation, sleeping while the
    /// bounded transmit ring is full.
    ///
    /// Returns the number of bytes accepted or an error if the runtime stops.
    pub fn write_all(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        let _output = self.lock_tty_output();
        SerialTxSender {
            shared: self.shared.clone(),
        }
        .write_all(bytes)
    }

    /// Writes every byte after expanding each line feed (`\n`) to CRLF
    /// (`\r\n`), sleeping while the bounded transmit ring is full.
    ///
    /// Returns the number of input bytes consumed, or an error if the runtime
    /// stops.
    pub fn write_text_all(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        let _output = self.lock_tty_output();
        SerialTxSender {
            shared: self.shared.clone(),
        }
        .write_text_all(bytes)
    }

    /// Formats `args` with LF-to-CRLF translation and writes the complete
    /// result, blocking as needed.
    ///
    /// Returns `fmt::Error` if the runtime stops while the text is written.
    pub fn write_fmt(&self, args: fmt::Arguments<'_>) -> fmt::Result {
        let _output = self.lock_tty_output();
        let mut writer = ActiveConsoleWriter {
            sender: SerialTxSender {
                shared: self.shared.clone(),
            },
        };
        writer.write_fmt(args)
    }

    /// Waits for queued TTY bytes, records already assigned to this UART, and
    /// UART hardware to become idle.
    ///
    /// The exclusive output lock prevents task writers from racing the drain;
    /// writes submitted after this call returns are not covered.
    ///
    /// Returns an error if the runtime is stopped or failed closed.
    pub fn wait_idle(&self) -> RuntimeResult {
        let _output = self.lock_tty_output();
        SerialOutputBarrier::new(self.shared.clone()).wait_idle()
    }

    /// Discards queued transmit data and asks the UART driver to drop
    /// in-progress transmit state where supported.
    ///
    /// Returns `OperationNotSupported` if the driver cannot discard transmit
    /// state, or a runtime error if the port is stopped or failed closed.
    pub fn discard_pending(&self) -> RuntimeResult {
        let _output = self.lock_tty_output();
        self.shared.ensure_started()?;
        self.shared
            .control
            .submit(ControlOp::DiscardTx, || self.shared.bridge.notify())
    }

    /// Runs an exclusive output transaction while holding the task output lock.
    ///
    /// If `drain` is set, first waits for queued output and hardware to become
    /// idle. The optional configuration is then applied, and `publish` runs
    /// while the output lock is still held so no task writer can interleave.
    /// Returns the first drain or configuration error without calling
    /// `publish`.
    pub fn reconfigure(
        &self,
        config: Option<Config>,
        drain: bool,
        publish: impl FnOnce(),
    ) -> RuntimeResult {
        let _output = self.lock_tty_output();
        let barrier = SerialOutputBarrier::new(self.shared.clone());
        if drain {
            barrier.wait_idle()?;
        }
        if let Some(config) = config {
            barrier.set_config(config)?;
        }
        publish();
        Ok(())
    }

    /// Returns the readiness source notified when output space becomes available or
    /// the runtime reports hangup or error events.
    pub fn poll_source(&self) -> Arc<Source> {
        self.shared.tx_source.clone()
    }
}

impl Readiness for SerialRxSubscription {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        self.shared.poll_input(q)
    }
}

impl RuntimeShared {
    fn poll_input(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(
            &self.rx_source,
            IoEvents::IN | IoEvents::ERR | IoEvents::HUP,
        );
        let mut events = IoEvents::empty();
        if !self.rx_observer.is_empty() {
            events |= IoEvents::IN;
        }
        if !self.started() {
            events |= IoEvents::ERR | IoEvents::HUP;
        }
        events
    }
}

impl SerialRxSubscription {
    pub(crate) fn event_waker(&self) -> Waker {
        Waker::from(Arc::new(ConsoleWake(self.shared.clone())))
    }

    pub(crate) fn wait_console_event_until(
        &self,
        logs: Option<&SerialLogSubscription>,
        ready: impl Fn() -> bool,
    ) -> RuntimeResult {
        if logs.is_some_and(|logs| !Arc::ptr_eq(&self.shared, &logs.shared)) {
            return Err(RuntimeError::OperationNotSupported);
        }
        self.shared.ensure_started()?;
        self.shared.console_progress.wait_until(|| {
            ready()
                || self.has_pending()
                || logs.is_some_and(SerialLogSubscription::has_pending)
                || !self.shared.started()
        });
        self.shared.ensure_started()
    }

    /// Non-blockingly drains up to `out.len()` buffered receive items.
    ///
    /// Returns the number of items copied and notifies the worker that queue
    /// space may have become available. No CR/LF or terminal translation is
    /// performed.
    pub fn drain(&self, out: &mut [RxItem]) -> usize {
        let count = self
            .consumer
            .lock()
            .as_mut()
            .map_or(0, |consumer| consumer.drain(out));
        notify_drained_space(count, || self.shared.bridge.notify());
        count
    }

    /// Blocks until RX data is available or the runtime stops.
    pub fn wait_readable(&self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared
            .rx_progress
            .wait_until(|| self.has_pending() || !self.shared.started());
        // A concurrent reader can drain the queue after the wake. That is
        // not a port shutdown; the caller retries the actual read.
        if self.has_pending() {
            Ok(())
        } else {
            self.shared.ensure_started()
        }
    }

    /// Discards buffered receive items and asks the worker to clear hardware
    /// and IRQ-latched receive sources.
    ///
    /// Returns an error if the UART runtime is stopped or failed closed.
    pub fn discard_pending(&self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.clear_pending();
        let result = self
            .shared
            .control
            .submit(ControlOp::DiscardRx, || self.shared.bridge.notify());
        self.clear_pending();
        result
    }

    /// Returns the readiness source notified with input readiness and runtime
    /// hangup/error events.
    pub fn poll_source(&self) -> Arc<Source> {
        self.shared.rx_source.clone()
    }

    pub(crate) fn wait_console_event(&self, logs: &SerialLogSubscription) -> RuntimeResult {
        if !Arc::ptr_eq(&self.shared, &logs.shared) {
            return Err(RuntimeError::OperationNotSupported);
        }
        self.shared.ensure_started()?;
        self.shared
            .console_progress
            .wait_until(|| self.has_pending() || logs.has_pending() || !self.shared.started());
        (self.has_pending() || logs.has_pending())
            .then_some(())
            .ok_or(RuntimeError::SerialNotStarted)
    }

    fn has_pending(&self) -> bool {
        !self.shared.rx_observer.is_empty()
    }

    fn clear_pending(&self) {
        if let Some(consumer) = self.consumer.lock().as_mut() {
            consumer.clear();
        }
        self.shared.bridge.notify();
    }
}

impl Drop for SerialRxSubscription {
    fn drop(&mut self) {
        let Some(consumer) = self.consumer.get_mut().take() else {
            return;
        };
        let mut available = self.shared.rx_subscription.lock_irqsave();
        debug_assert!(
            available.is_none(),
            "serial runtime cannot have two RX consumers"
        );
        if available.is_none() {
            *available = Some(consumer);
        }
    }
}

fn notify_drained_space(count: usize, notify_space: impl FnOnce()) {
    if count != 0 {
        notify_space();
    }
}

/// Returns all initialized UART runtime handles in discovery order.
///
/// Returns an empty slice before serial initialization has completed.
pub fn runtimes() -> &'static [SerialRuntimeHandle] {
    SERIAL_RUNTIMES.get().map_or(&[], Box::as_ref)
}

pub(crate) fn active_console() -> Option<&'static SerialRuntimeHandle> {
    runtimes().get(ACTIVE_CONSOLE.load(Ordering::Acquire))
}

pub(crate) fn init(primary_cpu: usize) {
    let log_mailbox = LOG_MAILBOX
        .call_once(|| Arc::new(LogMailbox::new(ax_percpu::cpu_num().max(1))))
        .clone();
    // `start` initializes the primary scheduler and IPI/IRQ framework
    // before serial discovery, so task-context doorbells are safe on this CPU.
    log_mailbox.mark_wake_ready(primary_cpu);
    let mut handles = Vec::new();
    for serial in ax_driver::serial::take_serial_devices() {
        match build_runtime(handles.len(), primary_cpu, serial, log_mailbox.clone()) {
            Ok(handle) => handles.push(handle),
            Err(err) => warn!("failed to initialize serial runtime: {err:?}"),
        }
    }
    SERIAL_RUNTIMES.call_once(|| handles.into_boxed_slice());
}

#[cfg(feature = "smp")]
pub(crate) fn mark_log_wake_ready(cpu_id: usize) {
    if let Some(log_mailbox) = LOG_MAILBOX.get() {
        log_mailbox.mark_wake_ready(cpu_id);
    }
}

fn build_runtime(
    index: usize,
    primary_cpu: usize,
    serial: SerialDevice,
    log_mailbox: Arc<LogMailbox>,
) -> RuntimeResult<SerialRuntimeHandle> {
    let SerialDevice {
        info,
        port,
        mut irq,
        register_gate,
    } = serial;
    let polling = info.irq.is_none();
    let bridge = Arc::new(RuntimeIrqBridge::new());
    let stats = Arc::new(SerialStatsAtomic::new());
    let register_gate: Arc<rdif_serial::UartRegisterGate<dyn rdif_serial::UartEmergencyTx>> =
        Arc::from(register_gate);
    let (irq_rx_producer, irq_rx_consumer) = spsc::channel(IRQ_RX_CAPACITY);
    let (rx_output_producer, rx_output_consumer) = spsc::channel(SUBSCRIPTION_RX_CAPACITY);
    let shared = Arc::new(RuntimeShared {
        index,
        info,
        owner_cpu: primary_cpu,
        #[cfg(feature = "fault-injection")]
        deferred_test_consumed: AtomicU8::new(0),
        polling,
        port: RawSpinLock::new(port),
        register_gate: register_gate.clone(),
        ingress: TxIngress::new(),
        log_mailbox,
        rx_observer: rx_output_consumer.observer(),
        rx_subscription: RawSpinLock::new(Some(rx_output_consumer)),
        log_subscription_gate: RawSpinLock::new(OrderedOutput::new(LOG_SUBSCRIPTION_CAPACITY)),
        log_subscription_active: AtomicBool::new(false),
        log_subscription_dropped_records: AtomicUsize::new(0),
        log_subscription_dropped_bytes: AtomicUsize::new(0),
        control: ControlQueue::new(),
        bridge: bridge.clone(),
        stats: stats.clone(),
        rx_source: Arc::new(Source::new()),
        tx_source: Arc::new(Source::new()),
        rx_progress: WaitQueue::new(),
        console_progress: WaitQueue::new(),
        tx_progress: WaitQueue::new(),
        tty_output_lock: SleepMutex::new_initialized(()),
        tty_output_contended: AtomicBool::new(false),
        log_barriers: AtomicUsize::new(0),
        lifecycle: RuntimeLifecycle::new(),
        faulted: AtomicBool::new(false),
        startup_baudrate: AtomicU32::new(0),
        irq_handle: OnceLock::new(),
        #[cfg(test)]
        irq_disable_busy: AtomicBool::new(false),
    });

    let worker = SerialWorker::new(shared.clone(), irq_rx_consumer, rx_output_producer);
    let owner_cpu =
        u32::try_from(primary_cpu).map_err(|_| RuntimeError::InvalidCpu { cpu: primary_cpu })?;
    let mut affinity = CpuSet::empty(ax_percpu::cpu_num());
    if !affinity.insert(CpuId::new(owner_cpu)) {
        return Err(RuntimeError::InvalidCpu { cpu: primary_cpu });
    }

    let pending_irq_registration = if let Some(binding) = shared.info.irq.clone() {
        let irq_id = crate::irq::resolve_binding_irq(binding).map_err(|error| {
            warn!(
                "failed to resolve serial IRQ for {}: {error:?}",
                shared.info.name
            );
            RuntimeError::from(error)
        })?;
        let callback_bridge = bridge.clone();
        let callback_stats = stats.clone();
        let mut callback_rx = RuntimeIrqPublisher {
            producer: irq_rx_producer,
            bridge: bridge.clone(),
            stats: stats.clone(),
        };
        let callback_gate = register_gate.clone();
        let request = serial_irq_request(
            ax_irq::IrqRequest::new(move |_| {
                let Some(_register_access) =
                    try_enter_irq_registers(&callback_gate, &callback_bridge)
                else {
                    return ax_irq::IrqReturn::Handled;
                };
                let Some(report) = irq.handle() else {
                    callback_stats.spurious_irq();
                    return ax_irq::IrqReturn::Unhandled;
                };
                let event = callback_rx.publish(report);
                mask_deferred_irq_rx(&mut *irq, event);
                callback_stats.handled_irq(event);
                callback_bridge.latch.publish(event);
                callback_bridge.notify();
                ax_irq::IrqReturn::Handled
            }),
            primary_cpu,
        );
        let handle = ax_irq::request_irq(irq_id, request).map_err(|error| {
            warn!(
                "failed to register serial IRQ for {}: {error:?}",
                shared.info.name
            );
            RuntimeError::from(error)
        })?;
        shared.irq_handle.call_once(|| handle);
        Some(PendingIrqRegistration(handle))
    } else {
        None
    };

    if let Err(error) = crate::thread::builder(alloc::format!("serial{index}-maint"))
        .stack_size(crate::thread::default_task_stack_size())
        .policy(serial_worker_policy())
        .affinity(affinity)
        .spawn(move || worker.run())
    {
        warn!(
            "failed to start serial maintenance worker for {}: {error}",
            shared.info.name
        );
        if let Some(registration) = pending_irq_registration {
            registration.rollback()?;
        }
        return Err(error.into());
    }
    info!(
        "serial runtime {} ready: cpu={}, irq={:?}, polling={}",
        shared.info.name, shared.owner_cpu, shared.info.irq, shared.polling
    );
    Ok(SerialRuntimeHandle { shared })
}

pub(crate) fn serial_irq_request(
    request: ax_irq::IrqRequest,
    owner_cpu: usize,
) -> ax_irq::IrqRequest {
    request
        .hard_handler()
        .share_mode(ax_irq::ShareMode::Shared)
        .placement(ax_irq::IrqPlacement::Prefer(ax_irq::CpuId(owner_cpu)))
        .auto_enable(ax_irq::AutoEnable::No)
}

/// IRQ-safe publication boundary captured beside the IRQ-owned driver endpoint.
///
/// The registered callback cannot reach the serial worker, control queue, or
/// device manager. It can only execute a bounded register transaction and
/// publish value reports into preallocated state.
struct RuntimeIrqPublisher {
    producer: SpscProducer<rdif_serial::RxSample>,
    bridge: Arc<RuntimeIrqBridge>,
    stats: Arc<SerialStatsAtomic>,
}

impl RuntimeIrqPublisher {
    fn publish(&mut self, mut report: rdif_serial::SerialIrqReport) -> rdif_serial::SerialIrqEvent {
        // Preserve the driver's bounded-IRQ decision. A fully drained UART
        // must remain armed while the owner transports its samples; masking a
        // small FIFO until task context runs can overflow at line rate.
        for &sample in report.rx.as_slice() {
            if self.producer.push(sample).is_err() {
                self.stats.add_rx_dropped(1);
                self.bridge.rx_overflow.store(true, Ordering::Release);
                report.event.rx_errors |= rdif_serial::RxErrorFlags::OVERRUN;
                report.event.rearm |= rdif_serial::SerialEventSet::RX;
            }
        }
        report.event
    }
}

fn mask_deferred_irq_rx(irq: &mut dyn rdif_serial::UartIrq, event: rdif_serial::SerialIrqEvent) {
    if event.rearm.intersects(rdif_serial::SerialEventSet::RX) {
        irq.mask(rdif_serial::SerialEventSet::RX);
    }
}

/// Publishes one complete ordinary record without waiting for UART progress.
pub(crate) fn try_publish_record(
    meta: ax_log::RecordMeta,
    args: fmt::Arguments<'_>,
) -> Option<ax_log::PublishStatus> {
    publish_record(meta, args, true)
}

/// Queues a bounded diagnostic without waking the serial worker or sending IPI.
///
/// Used when notification transport itself has failed. The record is consumed
/// by the active console's owner at its next local timeout, even with no other
/// serial events. No console or a full mailbox may drop it.
/// Unlike emergency output, this does not take permanent ownership of the UART.
#[cfg(any(
    test,
    feature = "fault-injection",
    all(
        feature = "uspace",
        not(feature = "host-test"),
        any(feature = "ipi", feature = "wake-ipi")
    )
))]
pub(crate) fn try_publish_deferred_record(
    meta: ax_log::RecordMeta,
    args: fmt::Arguments<'_>,
) -> Option<ax_log::PublishStatus> {
    publish_record(meta, args, false)
}

fn publish_record(
    meta: ax_log::RecordMeta,
    args: fmt::Arguments<'_>,
    wake_worker: bool,
) -> Option<ax_log::PublishStatus> {
    let index = ACTIVE_CONSOLE.load(Ordering::Acquire);
    let runtime = runtimes().get(index)?;
    if !runtime.shared.started() {
        return Some(ax_log::PublishStatus::Dropped);
    }
    let guard = ax_task::sync::PreemptIrqSaveGuard::new();
    // SAFETY: `guard` prevents task migration and local IRQ re-entry for the
    // whole callback; runtime CPU-local state is installed before handoff.
    let (outcome, log_wake_ready) = unsafe {
        ax_percpu::with_cpu_pin(|pin| {
            let cpu_id = ax_percpu::this_cpu_id_pinned(pin);
            let task_id = crate::task::thread::current::current_thread_id()
                .ok()
                .map(|thread| thread.as_u64());
            let timestamp_nanos = ax_time::monotonic_time().as_nanos() as u64;
            let record_meta = match meta.kind() {
                ax_log::RecordKind::Print => LogRecordMeta::print(timestamp_nanos, task_id),
                ax_log::RecordKind::Log => LogRecordMeta::log(timestamp_nanos, task_id),
            };
            (
                runtime.shared.publish_log(cpu_id, record_meta, args),
                runtime.shared.log_mailbox.wake_ready(cpu_id),
            )
        })
    }
    .unwrap_or_else(|_| (log_mailbox::PublishOutcome::dropped(0), false));
    drop(guard);
    runtime
        .shared
        .stats
        .add_log_dropped(outcome.dropped_source_bytes());
    runtime
        .shared
        .stats
        .add_log_dropped_records(outcome.dropped_records());
    match record_wake_context(
        outcome.published(),
        ax_irq::in_irq_context(),
        log_wake_ready,
        wake_worker,
    ) {
        RecordWakeContext::Interrupt => {
            runtime.shared.bridge.notify();
        }
        RecordWakeContext::Task => {
            runtime.shared.bridge.notify();
        }
        RecordWakeContext::None => {}
    }
    Some(if !outcome.published() {
        ax_log::PublishStatus::Dropped
    } else if outcome.truncated() {
        ax_log::PublishStatus::Truncated
    } else {
        ax_log::PublishStatus::Published
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordWakeContext {
    None,
    Interrupt,
    Task,
}

const fn record_wake_context(
    published: bool,
    in_irq_context: bool,
    log_wake_ready: bool,
    wake_worker: bool,
) -> RecordWakeContext {
    if !wake_worker || !published || !log_wake_ready {
        RecordWakeContext::None
    } else if in_irq_context {
        RecordWakeContext::Interrupt
    } else {
        RecordWakeContext::Task
    }
}

/// Synchronously streams one emergency record without the log mailbox.
pub(crate) fn emergency_write(args: fmt::Arguments<'_>) -> Option<usize> {
    let index = ACTIVE_CONSOLE.load(Ordering::Acquire);
    let runtime = runtimes().get(index)?;
    if runtime.shared.ensure_started() == Err(RuntimeError::SerialNotStarted) {
        return Some(0);
    }
    let Some(_formatting) = EmergencyFormatting::try_enter() else {
        runtime.shared.stats.add_log_dropped_records(1);
        return Some(0);
    };
    let Some(register_access) = claim_emergency_registers(&runtime.shared.register_gate) else {
        runtime.shared.stats.add_log_dropped_records(1);
        return Some(0);
    };
    let mut writer = EmergencyWriter::new(register_access);
    writer.begin_record();
    if writer.write_fmt(args).is_err() {
        runtime.shared.stats.add_log_dropped_records(1);
    }
    Some(writer.source_written)
}

const EMERGENCY_CLAIM_ATTEMPTS: usize = 4096;
static EMERGENCY_FORMATTING: AtomicBool = AtomicBool::new(false);

fn claim_emergency_registers(
    gate: &rdif_serial::UartRegisterGate<dyn rdif_serial::UartEmergencyTx>,
) -> Option<rdif_serial::UartEmergencyAccess<'_, dyn rdif_serial::UartEmergencyTx>> {
    for _ in 0..EMERGENCY_CLAIM_ATTEMPTS {
        if let Some(access) = gate.try_begin_emergency() {
            return Some(access);
        }
        core::hint::spin_loop();
    }
    None
}

struct EmergencyFormatting;

impl EmergencyFormatting {
    fn try_enter() -> Option<Self> {
        EMERGENCY_FORMATTING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for EmergencyFormatting {
    fn drop(&mut self) {
        EMERGENCY_FORMATTING.store(false, Ordering::Release);
    }
}

struct EmergencyWriter<'a, E: rdif_serial::UartEmergencyTx + ?Sized> {
    access: rdif_serial::UartEmergencyAccess<'a, E>,
    source_written: usize,
}

const EMERGENCY_RECORD_BOUNDARY: &[u8] = b"\x1b[0m\r\n";

impl<'a, E: rdif_serial::UartEmergencyTx + ?Sized> EmergencyWriter<'a, E> {
    const fn new(access: rdif_serial::UartEmergencyAccess<'a, E>) -> Self {
        Self {
            access,
            source_written: 0,
        }
    }

    fn begin_record(&self) {
        self.write_all_blocking(EMERGENCY_RECORD_BOUNDARY);
    }

    fn write_all_blocking(&self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let written = self.access.try_write(bytes).min(bytes.len());
            if written == 0 {
                core::hint::spin_loop();
            } else {
                bytes = &bytes[written..];
            }
        }
    }
}

impl<E: rdif_serial::UartEmergencyTx + ?Sized> Write for EmergencyWriter<'_, E> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut remaining = text.as_bytes();
        while let Some(newline) = remaining.iter().position(|&byte| byte == b'\n') {
            self.write_all_blocking(&remaining[..newline]);
            self.write_all_blocking(b"\r\n");
            remaining = &remaining[newline + 1..];
        }
        self.write_all_blocking(remaining);
        self.source_written = self.source_written.saturating_add(text.len());
        Ok(())
    }
}

struct ActiveConsoleWriter {
    sender: SerialTxSender,
}

impl Write for ActiveConsoleWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.sender
            .write_text_all(text.as_bytes())
            .map(|_| ())
            .map_err(|_| fmt::Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingEmergencyTx(&'static std::sync::Mutex<Vec<u8>>);

    impl rdif_serial::UartEmergencyTx for RecordingEmergencyTx {
        unsafe fn mask_interrupts_unlocked(&self) {}

        unsafe fn try_write_unlocked(&self, bytes: &[u8]) -> usize {
            self.0.lock().unwrap().extend_from_slice(bytes);
            bytes.len()
        }
    }

    struct ChunkedEmergencyTx(&'static AtomicUsize);

    impl rdif_serial::UartEmergencyTx for ChunkedEmergencyTx {
        unsafe fn mask_interrupts_unlocked(&self) {}

        unsafe fn try_write_unlocked(&self, bytes: &[u8]) -> usize {
            let written = bytes.len().min(7);
            self.0.fetch_add(written, Ordering::Relaxed);
            written
        }
    }

    struct RecordingIrq {
        masked: rdif_serial::SerialEventSet,
    }

    #[test]
    fn failed_closed_runtime_cannot_return_to_dormant_or_started() {
        let lifecycle = RuntimeLifecycle::new();

        assert_eq!(
            lifecycle.ensure_started(),
            Err(RuntimeError::SerialNotStarted)
        );
        lifecycle.set_started(true);
        assert!(lifecycle.ensure_started().is_ok());

        lifecycle.fail_closed();
        assert_eq!(
            lifecycle.ensure_available(),
            Err(RuntimeError::ConsoleFailedClosed)
        );
        assert_eq!(
            lifecycle.ensure_started(),
            Err(RuntimeError::ConsoleFailedClosed)
        );

        lifecycle.set_started(false);
        lifecycle.set_started(true);
        assert_eq!(
            lifecycle.ensure_started(),
            Err(RuntimeError::ConsoleFailedClosed)
        );
    }

    impl rdif_serial::UartIrq for RecordingIrq {
        fn mask(&mut self, sources: rdif_serial::SerialEventSet) {
            self.masked |= sources;
        }

        fn handle(&mut self) -> Option<rdif_serial::SerialIrqReport> {
            None
        }
    }

    #[test]
    fn emergency_writer_streams_a_record_larger_than_the_former_buffer() {
        static HARDWARE_BYTES: AtomicUsize = AtomicUsize::new(0);

        HARDWARE_BYTES.store(0, Ordering::Relaxed);
        let gate = rdif_serial::UartRegisterGate::new(ChunkedEmergencyTx(&HARDWARE_BYTES));
        let access = gate.try_begin_emergency().expect("emergency takeover");
        let mut writer = EmergencyWriter::new(access);
        let payload = "x".repeat(2_048);

        writer.write_str(&payload).unwrap();
        writer.write_str("\nBACKTRACE_END").unwrap();

        assert_eq!(writer.source_written, payload.len() + 14);
        assert_eq!(HARDWARE_BYTES.load(Ordering::Relaxed), payload.len() + 15);
        assert!(gate.try_enter().is_none());
    }

    #[test]
    fn emergency_writer_starts_a_terminal_safe_record() {
        let hardware: &'static std::sync::Mutex<Vec<u8>> =
            Box::leak(Box::new(std::sync::Mutex::new(Vec::new())));
        let gate = rdif_serial::UartRegisterGate::new(RecordingEmergencyTx(hardware));
        let access = gate.try_begin_emergency().expect("emergency takeover");
        let mut writer = EmergencyWriter::new(access);
        let payload = "ARCEOS_PANIC_EMERGENCY\n";

        writer.begin_record();
        writer.write_str(payload).unwrap();

        let bytes = hardware.lock().unwrap();
        assert_eq!(
            bytes.as_slice(),
            b"\x1b[0m\r\nARCEOS_PANIC_EMERGENCY\r\n",
            "the panic marker must not become the final byte of an interrupted ANSI sequence"
        );
        assert_eq!(writer.source_written, payload.len());
    }

    #[test]
    fn serial_worker_uses_linux_console_worker_priority() {
        assert_eq!(
            serial_worker_policy(),
            SchedulePolicy::fair(Nice::new(-20).unwrap(), FairMode::Normal)
        );
    }

    #[test]
    fn irq_report_drops_only_after_the_preallocated_ring_is_full() {
        let bridge = Arc::new(RuntimeIrqBridge::new());
        let stats = Arc::new(SerialStatsAtomic::new());
        let (producer, mut consumer) = spsc::channel(2);
        let mut publisher = RuntimeIrqPublisher {
            producer,
            bridge: bridge.clone(),
            stats: stats.clone(),
        };
        let samples = [
            rdif_serial::RxSample {
                byte: Some(1),
                ..rdif_serial::RxSample::default()
            },
            rdif_serial::RxSample {
                byte: Some(2),
                ..rdif_serial::RxSample::default()
            },
            rdif_serial::RxSample {
                byte: Some(3),
                ..rdif_serial::RxSample::default()
            },
        ];
        let mut batch = rdif_serial::IrqRxBatch::new();
        for sample in samples {
            batch.try_push(sample).unwrap();
        }
        let event = publisher.publish(rdif_serial::SerialIrqReport::new(
            rdif_serial::SerialIrqEvent::default(),
            batch,
        ));

        assert_eq!(consumer.pop().and_then(|sample| sample.byte), Some(1));
        assert_eq!(consumer.pop().and_then(|sample| sample.byte), Some(2));
        assert!(consumer.pop().is_none());
        assert_eq!(stats.snapshot().rx_dropped, 1);
        assert!(bridge.rx_overflow.load(Ordering::Acquire));
        assert!(event.rx_errors.contains(rdif_serial::RxErrorFlags::OVERRUN));
        assert!(event.rearm.contains(rdif_serial::SerialEventSet::RX));
    }

    #[test]
    fn fully_drained_rx_irq_keeps_hardware_source_armed() {
        let bridge = Arc::new(RuntimeIrqBridge::new());
        let stats = Arc::new(SerialStatsAtomic::new());
        let (producer, mut consumer) = spsc::channel(2);
        let mut publisher = RuntimeIrqPublisher {
            producer,
            bridge,
            stats,
        };
        let mut batch = rdif_serial::IrqRxBatch::new();
        batch
            .try_push(rdif_serial::RxSample {
                byte: Some(b'x'),
                ..rdif_serial::RxSample::default()
            })
            .unwrap();

        let event = publisher.publish(rdif_serial::SerialIrqReport::new(
            rdif_serial::SerialIrqEvent {
                events: rdif_serial::SerialEventSet::RX_DATA,
                ..rdif_serial::SerialIrqEvent::default()
            },
            batch,
        ));

        assert_eq!(consumer.pop().and_then(|sample| sample.byte), Some(b'x'));
        assert!(
            !event.rearm.contains(rdif_serial::SerialEventSet::RX),
            "a drained IRQ must not leave a small UART FIFO masked until the owner task runs"
        );
    }

    #[test]
    fn deferred_rx_masks_only_the_uart_source() {
        let mut irq = RecordingIrq {
            masked: rdif_serial::SerialEventSet::empty(),
        };
        mask_deferred_irq_rx(
            &mut irq,
            rdif_serial::SerialIrqEvent {
                rearm: rdif_serial::SerialEventSet::RX | rdif_serial::SerialEventSet::TX_SPACE,
                ..rdif_serial::SerialIrqEvent::default()
            },
        );

        assert_eq!(irq.masked, rdif_serial::SerialEventSet::RX);
    }

    #[test]
    fn subscription_drain_notifies_a_worker_waiting_for_output_space() {
        let (mut producer, consumer) = spsc::channel(1);
        producer.push(RxItem::Overrun).unwrap();
        let mut consumer = consumer;
        let mut item = [RxItem::default()];
        let mut notify_count = 0;

        let count = consumer.drain(&mut item);
        notify_drained_space(count, || notify_count += 1);
        assert_eq!(count, 1);
        assert_eq!(item, [RxItem::Overrun]);
        assert_eq!(notify_count, 1);
    }

    #[test]
    fn serial_irq_defers_single_target_delivery_when_the_worker_is_unreachable() {
        use irq_framework::{
            CpuId, CpuMask, HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqId, IrqLineState, IrqOps,
            IrqRequest, IrqReturn, Registry, ShareMode,
        };

        struct Controller(std::sync::Mutex<IrqLineState>);

        impl IrqOps for Controller {
            type LocalIrqState = ();

            fn current_cpu(&self) -> CpuId {
                CpuId(1)
            }
            fn cpu_online(&self, cpu: CpuId) -> bool {
                cpu.0 < 3
            }
            fn in_irq_context(&self) -> bool {
                false
            }
            fn local_irq_save(&self) {}
            fn local_irq_restore(&self, _: ()) {}
            fn relax(&self) {
                std::thread::yield_now();
            }

            fn run_on_cpu_sync(
                &self,
                cpu: CpuId,
                f: unsafe fn(*mut ()),
                arg: *mut (),
            ) -> Result<(), IrqError> {
                assert!(matches!(cpu, CpuId(1 | 2)));
                assert!(arg.is_null());
                // SAFETY: this single-threaded fixture only receives the
                // global entry barrier, which has no argument or CPU state.
                unsafe { f(arg) };
                Ok(())
            }

            fn reachable_cpus(&self, _: IrqId) -> Result<CpuMask, IrqError> {
                CpuMask::try_from_cpus([CpuId(1), CpuId(2)])
            }

            fn global_state(&self, _: IrqId) -> Result<IrqLineState, IrqError> {
                Ok(*self.0.lock().unwrap())
            }

            fn set_affinity(&self, _: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
                self.0.lock().unwrap().affinity = affinity;
                Ok(())
            }

            fn set_enabled(
                &self,
                _: IrqId,
                _: Option<CpuId>,
                enabled: bool,
            ) -> Result<(), IrqError> {
                self.0.lock().unwrap().enabled = enabled;
                Ok(())
            }

            fn is_enabled(&self, _: IrqId, _: Option<CpuId>) -> Result<bool, IrqError> {
                Ok(self.0.lock().unwrap().enabled)
            }

            fn is_pending(&self, _: IrqId, _: Option<CpuId>) -> Result<bool, IrqError> {
                Err(IrqError::Unsupported)
            }

            fn is_in_service(&self, _: IrqId, _: Option<CpuId>) -> Result<bool, IrqError> {
                Err(IrqError::Unsupported)
            }
        }

        let registry = Registry::new(Controller(std::sync::Mutex::new(IrqLineState {
            affinity: IrqAffinity::Any,
            enabled: false,
        })));
        let irq = IrqId::new(IrqDomainId(9), HwIrq(10));
        let request = serial_irq_request(IrqRequest::new(|_| IrqReturn::Handled), 0);
        let owner = registry.request(irq, request).unwrap();
        assert_eq!(registry.affinity(owner), Ok(IrqAffinity::Fixed(CpuId(1))));
        let status = registry.status(owner).unwrap();
        assert!(!status.action_enabled && !status.line_enabled);
        registry.enable(owner).unwrap();
        let observer = registry
            .request(
                irq,
                IrqRequest::new(|_| IrqReturn::Unhandled)
                    .hard_handler()
                    .share_mode(ShareMode::Shared),
            )
            .unwrap();
        assert_eq!(registry.affinity(observer), registry.affinity(owner));
        assert!(registry.status(owner).unwrap().line_enabled);
        registry.free(observer).unwrap();
        registry.free(owner).unwrap();
    }

    #[test]
    fn serial_work_is_coalesced_by_the_irq_doorbell() {
        let bridge = RuntimeIrqBridge::new();

        bridge.notify();

        assert!(bridge.worker_signal.is_pending());
    }

    #[test]
    fn irq_gate_conflict_is_published_for_task_context_retry() {
        let bridge = RuntimeIrqBridge::new();
        let gate = UartRegisterGate::new(());
        let _owner = gate.try_enter().expect("first register owner");

        assert!(try_enter_irq_registers(&gate, &bridge).is_none());
        assert!(
            bridge.take_register_retry(),
            "the hard-IRQ path must not silently discard an event while emergency TX owns \
             registers"
        );
        assert!(bridge.worker_signal.is_pending());
    }

    #[test]
    fn absent_runtime_console_preserves_early_publication_fallback() {
        ACTIVE_CONSOLE.store(NO_ACTIVE_CONSOLE, Ordering::Release);
        assert_eq!(
            try_publish_record(ax_log::RecordMeta::print(), format_args!("fallback")),
            None
        );
    }

    #[test]
    fn early_secondary_log_does_not_wake_before_log_wake_ready() {
        assert_eq!(
            record_wake_context(true, false, false, true),
            RecordWakeContext::None
        );
        assert_eq!(
            record_wake_context(true, false, true, true),
            RecordWakeContext::Task
        );
        assert_eq!(
            record_wake_context(true, true, false, true),
            RecordWakeContext::None
        );
        assert_eq!(
            record_wake_context(true, true, true, true),
            RecordWakeContext::Interrupt
        );
    }

    #[test]
    fn wake_ready_transition_preserves_early_secondary_records() {
        const OWNER: usize = 7;
        let mailbox = Arc::new(LogMailbox::new(2));
        assert!(mailbox.claim(OWNER));

        let early = mailbox.try_publish(
            1,
            LogRecordMeta::log(1, None),
            format_args!("secondary started\n"),
        );
        assert!(early.published());
        assert_eq!(
            record_wake_context(early.published(), false, mailbox.wake_ready(1), true),
            RecordWakeContext::None
        );

        mailbox.mark_wake_ready(1);
        let ready = mailbox.try_publish(
            1,
            LogRecordMeta::log(2, Some(8)),
            format_args!("secondary init OK\n"),
        );
        assert!(ready.published());
        assert_eq!(
            record_wake_context(ready.published(), false, mailbox.wake_ready(1), true),
            RecordWakeContext::Task
        );

        let deferred = mailbox.try_publish(
            1,
            LogRecordMeta::log(3, Some(8)),
            format_args!("IPI delivery failed\n"),
        );
        assert!(deferred.published());
        for in_irq_context in [false, true] {
            assert_eq!(
                record_wake_context(
                    deferred.published(),
                    in_irq_context,
                    mailbox.wake_ready(1),
                    false,
                ),
                RecordWakeContext::None,
            );
        }

        let mut reader = mailbox.reader();
        assert!(
            reader
                .take(OWNER)
                .is_some_and(|record| record.record.bytes().ends_with(b"secondary started\r\n"))
        );
        assert!(
            reader
                .take(OWNER)
                .is_some_and(|record| record.record.bytes().ends_with(b"secondary init OK\r\n"))
        );
        assert!(
            reader
                .take(OWNER)
                .is_some_and(|record| record.record.bytes().ends_with(b"IPI delivery failed\r\n"))
        );
        assert!(reader.take(OWNER).is_none());
    }
}
