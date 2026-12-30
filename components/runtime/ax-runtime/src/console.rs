//! Sleepable task-context access to the runtime-owned physical console.
//!
//! This layer owns console selection and handoff. It deliberately exposes raw
//! receive items and complete log records; line discipline and terminal ABI
//! policy remain in the consuming OS.

use alloc::{boxed::Box, sync::Arc};
use core::{
    fmt::{self, Write},
    task::Waker,
};

use ax_lazyinit::OnceLock;
use ax_plat::console::SerialAddress;
use ax_sync::Mutex;
use axpoll::{IoEvents, Query, Readiness, Source};

pub use crate::serial::RxItem;
use crate::{
    RuntimeError, RuntimeResult,
    raw_console::RawConsoleInput,
    serial,
    structured_log::{RuntimeLogContext, write_record},
    task::sync::RawSpinLock,
};

static ACTIVATION: OnceLock<ConsoleActivation> = OnceLock::new();
static TTY_NUMBERS: OnceLock<Box<[Option<usize>]>> = OnceLock::new();
// Task writers take these in order. Log publishers take only the hardware
// lock, so early CPUs and interrupt context never touch task-owned state.
static RAW_OUTPUT_LOCK: Mutex<()> = Mutex::new(());
static RAW_HARDWARE_LOCK: RawSpinLock<()> = RawSpinLock::new(());
static RAW_OUTPUT_SOURCE: OnceLock<Arc<Source>> = OnceLock::new();

/// Result of selecting the firmware console before secondary CPUs start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleActivation {
    /// One serial runtime owns the physical console.
    Active {
        runtime_index: usize,
        tty_number: usize,
    },
    /// No compatible runtime UART was discovered; the HAL console remains the
    /// sole owner.
    RawHal(ConsoleUnavailable),
    /// No runtime may use the former early console after this point.
    FailedClosed(ConsoleUnavailable),
}

/// Why no task-context serial console was activated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleUnavailable {
    NoSerialDevice,
    NoHardwareSelected,
    SelectedDeviceNotFound,
    NoTtyS0Fallback,
    EarlyUartMismatch,
    HandoffFailed,
    RuntimeAdoptFailed,
    RuntimeStartupFailed,
    LogRoutingBusy,
}

/// Selects, starts, and commits the sole runtime console before SMP startup.
pub(crate) fn activate_before_smp() -> ConsoleActivation {
    if let Some(activation) = ACTIVATION.get().copied() {
        return activation;
    }

    let runtimes = serial::runtimes();
    let tty_numbers = initialize_tty_numbers(runtimes);
    let selection = select_runtime(runtimes, tty_numbers, ax_plat::console::device_id());
    let (runtime_index, tty_number) = match selection {
        Ok(selection) => selection,
        Err(unavailable) => return use_raw_hal(unavailable),
    };

    let runtime = &runtimes[runtime_index];
    let start = match console_start(
        ax_plat::console::early_serial_address(),
        runtime.info().address,
    ) {
        Ok(start) => start,
        Err(unavailable) => return use_raw_hal(unavailable),
    };

    if runtime.begin_console_handoff().is_err() {
        return fail_closed(runtime, ConsoleUnavailable::HandoffFailed);
    }
    let started = match start {
        ConsoleStart::Adopt => runtime
            .adopt_prepared_console()
            .map_err(|_| ConsoleUnavailable::RuntimeAdoptFailed),
        ConsoleStart::Configure => runtime
            .start(cold_console_config(runtime.info().initial_baudrate))
            .map_err(|_| ConsoleUnavailable::RuntimeStartupFailed),
    };
    if let Err(unavailable) = started {
        return fail_closed(runtime, unavailable);
    }
    if let Err(error) = runtime.commit_console_handoff() {
        let reason = if error == RuntimeError::SerialConsoleBusy {
            ConsoleUnavailable::LogRoutingBusy
        } else {
            ConsoleUnavailable::HandoffFailed
        };
        return fail_closed(runtime, reason);
    }

    let activation = ConsoleActivation::Active {
        runtime_index,
        tty_number,
    };
    ACTIVATION.call_once(|| activation);
    activation
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConsoleStart {
    Adopt,
    Configure,
}

fn console_start(
    early: Option<SerialAddress>,
    candidate: SerialAddress,
) -> Result<ConsoleStart, ConsoleUnavailable> {
    match early {
        Some(address) if address == candidate => Ok(ConsoleStart::Adopt),
        Some(_) => Err(ConsoleUnavailable::EarlyUartMismatch),
        None => Ok(ConsoleStart::Configure),
    }
}

fn cold_console_config(baud_hint: u32) -> rdif_serial::Config {
    use rdif_serial::{DataBits, Parity, StopBits};

    const DEFAULT_CONSOLE_BAUDRATE: u32 = 115_200;
    let baudrate = core::num::NonZeroU32::new(baud_hint)
        .map_or(DEFAULT_CONSOLE_BAUDRATE, core::num::NonZeroU32::get);
    rdif_serial::Config::new()
        .baudrate(baudrate)
        .data_bits(DataBits::Eight)
        .stop_bits(StopBits::One)
        .parity(Parity::None)
}

fn use_raw_hal(reason: ConsoleUnavailable) -> ConsoleActivation {
    let activation = raw_hal_activation(reason);
    ACTIVATION.call_once(|| activation);
    activation
}

const fn raw_hal_activation(reason: ConsoleUnavailable) -> ConsoleActivation {
    ConsoleActivation::RawHal(reason)
}

fn fail_closed(
    runtime: &serial::SerialRuntimeHandle,
    reason: ConsoleUnavailable,
) -> ConsoleActivation {
    runtime.fail_console_closed();
    ax_plat::console::fail_runtime_handoff_closed();
    let activation = ConsoleActivation::FailedClosed(reason);
    ACTIVATION.call_once(|| activation);
    activation
}

fn select_runtime(
    runtimes: &[serial::SerialRuntimeHandle],
    tty_numbers: &[Option<usize>],
    selected: ax_plat::console::ConsoleDeviceIdResult,
) -> Result<(usize, usize), ConsoleUnavailable> {
    let candidates = runtimes
        .iter()
        .zip(tty_numbers.iter().copied())
        .map(|(runtime, tty_number)| {
            (
                ax_plat::console::ConsoleDeviceId(runtime.info().device_id.into()),
                tty_number,
            )
        })
        .collect::<alloc::vec::Vec<_>>();
    select_candidate(&candidates, selected)
}

fn select_candidate(
    candidates: &[(ax_plat::console::ConsoleDeviceId, Option<usize>)],
    selected: ax_plat::console::ConsoleDeviceIdResult,
) -> Result<(usize, usize), ConsoleUnavailable> {
    if candidates.is_empty() {
        return Err(ConsoleUnavailable::NoSerialDevice);
    }
    use ax_plat::console::{ConsoleDeviceIdError as Error, ConsoleSelection};
    let (selection, missing) = match selected {
        Ok(selection) => (selection, ConsoleUnavailable::SelectedDeviceNotFound),
        Err(Error::NotSpecified) => (
            ConsoleSelection::TtyS(0),
            ConsoleUnavailable::NoTtyS0Fallback,
        ),
        Err(Error::NoHardwareDevice) => return Err(ConsoleUnavailable::NoHardwareSelected),
        Err(Error::DeviceNotFound) => return Err(ConsoleUnavailable::SelectedDeviceNotFound),
    };
    candidates
        .iter()
        .enumerate()
        .find_map(|(index, &(id, number))| {
            let number = number?;
            let matches = match selection {
                ConsoleSelection::Device(target) => id == target,
                ConsoleSelection::TtyS(target) => number == target,
            };
            matches.then_some((index, number))
        })
        .ok_or(missing)
}

/// Returns the Linux-compatible `ttyS` number assigned to a serial runtime.
pub fn tty_number(runtime: &serial::SerialRuntimeHandle) -> Option<usize> {
    let index = serial::runtimes()
        .iter()
        .position(|candidate| candidate.info().device_id == runtime.info().device_id)?;
    TTY_NUMBERS.get()?.get(index).copied().flatten()
}

fn initialize_tty_numbers(runtimes: &[serial::SerialRuntimeHandle]) -> &'static [Option<usize>] {
    TTY_NUMBERS.call_once(|| {
        assign_tty_numbers(
            &runtimes
                .iter()
                .map(|runtime| runtime.info().alias_index)
                .collect::<alloc::vec::Vec<_>>(),
        )
        .into_boxed_slice()
    })
}

fn activation() -> Option<ConsoleActivation> {
    ACTIVATION.get().copied()
}

/// Returns whether this runtime owns the active physical console.
pub fn is_active(runtime: &serial::SerialRuntimeHandle) -> bool {
    serial::active_console()
        .is_some_and(|active| active.info().device_id == runtime.info().device_id)
}

fn inactive_console_error(activation: Option<ConsoleActivation>) -> RuntimeError {
    match activation {
        Some(ConsoleActivation::FailedClosed(_)) | Some(ConsoleActivation::Active { .. }) => {
            RuntimeError::ConsoleFailedClosed
        }
        Some(ConsoleActivation::RawHal(_)) | None => RuntimeError::SerialNotStarted,
    }
}

/// Observe the active input queue without acquiring its unique consumer.
pub fn poll_input(q: &mut Query<'_>) -> IoEvents {
    if let Some(runtime) = serial::active_console() {
        return runtime.poll_input(q);
    }
    match activation() {
        Some(ConsoleActivation::RawHal(_)) => crate::raw_console::poll_input(q),
        _ => IoEvents::ERR,
    }
}

/// Takes the unique raw input capability for the active console.
pub fn take_input() -> RuntimeResult<TaskConsoleInput> {
    if let Some(runtime) = serial::active_console() {
        return runtime
            .take_rx_subscription()
            .map(|inner| TaskConsoleInput {
                inner: TaskConsoleInputInner::Runtime(inner),
            })
            .ok_or(RuntimeError::SerialConsoleBusy);
    }
    match activation() {
        Some(ConsoleActivation::RawHal(_)) => Ok(TaskConsoleInput {
            inner: TaskConsoleInputInner::RawHal(crate::raw_console::take_input()?),
        }),
        activation => Err(inactive_console_error(activation)),
    }
}

/// Returns a cloneable output capability for the active console.
pub fn output() -> RuntimeResult<TaskConsoleOutput> {
    if let Some(runtime) = serial::active_console() {
        return Ok(TaskConsoleOutput {
            inner: TaskConsoleOutputInner::Runtime(runtime.task_output()),
        });
    }
    match activation() {
        Some(ConsoleActivation::RawHal(_)) => Ok(TaskConsoleOutput {
            inner: TaskConsoleOutputInner::RawHal,
        }),
        activation => Err(inactive_console_error(activation)),
    }
}

/// Takes the unique complete-log-record subscription for the active console.
pub fn subscribe_logs() -> RuntimeResult<ConsoleLogSubscription> {
    let runtime = serial::active_console().ok_or_else(|| match activation() {
        Some(ConsoleActivation::RawHal(_)) => RuntimeError::OperationNotSupported,
        activation => inactive_console_error(activation),
    })?;
    runtime
        .take_log_subscription()
        .map(|inner| ConsoleLogSubscription { inner })
        .ok_or(RuntimeError::SerialConsoleBusy)
}

/// Serializes one ordinary log record with raw-HAL task output when no runtime
/// UART exists. Failed-closed ownership consumes the record without touching
/// the former early console.
pub(crate) fn try_publish_without_runtime(
    meta: ax_log::RecordMeta,
    context: RuntimeLogContext,
    args: fmt::Arguments<'_>,
) -> Option<ax_log::PublishStatus> {
    match activation()? {
        ConsoleActivation::RawHal(_) => {
            // Logging can run on a secondary CPU before its scheduler has
            // installed a current task, or from interrupt context. A
            // sleepable mutex is therefore never a valid record arbiter.
            Some(publish_raw_record(meta, context, args, &mut RawHalWriter))
        }
        ConsoleActivation::Active { .. } | ConsoleActivation::FailedClosed(_) => {
            Some(ax_log::PublishStatus::Dropped)
        }
    }
}

fn publish_raw_record(
    meta: ax_log::RecordMeta,
    context: RuntimeLogContext,
    args: fmt::Arguments<'_>,
    writer: &mut impl Write,
) -> ax_log::PublishStatus {
    let Some(_hardware) = RAW_HARDWARE_LOCK.try_lock_irqsave() else {
        return ax_log::PublishStatus::Dropped;
    };
    if write_record(writer, meta, context, args).is_ok() {
        ax_log::PublishStatus::Published
    } else {
        ax_log::PublishStatus::Dropped
    }
}

/// Unique raw RX capability. It performs no CR/LF or terminal transformation.
pub struct TaskConsoleInput {
    inner: TaskConsoleInputInner,
}

enum TaskConsoleInputInner {
    Runtime(serial::SerialRxSubscription),
    RawHal(RawConsoleInput),
}

impl Readiness for TaskConsoleInput {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.poll_ready(q),
            TaskConsoleInputInner::RawHal(inner) => inner.poll_ready(q),
        }
    }
}

impl TaskConsoleInput {
    /// Drains up to `out.len()` buffered raw receive items without blocking.
    ///
    /// Returns the number of items copied. No CR/LF or line-discipline
    /// translation is performed.
    pub fn try_read(&self, out: &mut [RxItem]) -> usize {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.drain(out),
            TaskConsoleInputInner::RawHal(inner) => inner.try_read(out),
        }
    }

    /// Blocks until at least one raw receive item is available.
    ///
    /// After waiting, returns an error if a runtime-backed console has stopped
    /// or permanently failed closed.
    pub fn wait_readable(&self) -> RuntimeResult {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.wait_readable(),
            TaskConsoleInputInner::RawHal(inner) => {
                inner.wait_readable();
                Ok(())
            }
        }
    }

    /// Blocks until at least one raw receive item is available and copies
    /// buffered items into `out`.
    ///
    /// Returns `Ok(0)` immediately when `out` is empty. Returns an error if the
    /// console becomes unavailable while waiting.
    pub fn read(&self, out: &mut [RxItem]) -> RuntimeResult<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let read = self.try_read(out);
            if read != 0 {
                return Ok(read);
            }
            self.wait_readable()?;
        }
    }

    /// Discards unread buffered receive data, including data pending in the
    /// hardware or worker path where the active console supports it.
    ///
    /// Returns an error if a runtime-backed console is stopped or failed
    /// closed.
    pub fn discard_pending(&self) -> RuntimeResult {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.discard_pending(),
            TaskConsoleInputInner::RawHal(inner) => {
                inner.discard_pending();
                Ok(())
            }
        }
    }

    /// Returns the readiness source signalled when input becomes available or the
    /// input path reports a hangup or error.
    pub fn poll_source(&self) -> Arc<Source> {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.poll_source(),
            TaskConsoleInputInner::RawHal(inner) => inner.poll_source(),
        }
    }

    /// Sleeps until either RX or a complete subscribed log record is ready.
    pub fn wait_event(&self, logs: &ConsoleLogSubscription) -> RuntimeResult {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.wait_console_event(&logs.inner),
            TaskConsoleInputInner::RawHal(inner) => {
                inner.wait_readable();
                Ok(())
            }
        }
    }

    /// Returns a waker for task-context publishers of external readiness.
    ///
    /// Publish the condition before waking, and include that condition in
    /// [`Self::wait_event_until`]. Waking alone does not make the wait complete.
    /// The waker keeps its console runtime alive, without retaining this RX lease.
    pub fn event_waker(&self) -> Waker {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => inner.event_waker(),
            TaskConsoleInputInner::RawHal(inner) => inner.event_waker(),
        }
    }

    /// Waits without a timer for RX, optional logs, or external readiness.
    ///
    /// `ready` runs in task context without the wait-queue lock. It must observe
    /// durable state published before calling [`Self::event_waker`]'s waker.
    /// The queue's registration protocol prevents a lost wake between checking
    /// that state and parking. The predicate must not consume the readiness.
    /// Runtime shutdown remains an error; raw-HAL input rejects log subscriptions.
    pub fn wait_event_until(
        &self,
        logs: Option<&ConsoleLogSubscription>,
        ready: impl Fn() -> bool,
    ) -> RuntimeResult {
        match &self.inner {
            TaskConsoleInputInner::Runtime(inner) => {
                inner.wait_console_event_until(logs.map(|logs| &logs.inner), ready)
            }
            TaskConsoleInputInner::RawHal(inner) => {
                if logs.is_some() {
                    return Err(RuntimeError::OperationNotSupported);
                }
                inner.wait_readable_until(ready);
                Ok(())
            }
        }
    }
}

/// Cloneable output capability. All clones share one sleepable output lock.
#[derive(Clone)]
pub struct TaskConsoleOutput {
    inner: TaskConsoleOutputInner,
}

#[derive(Clone)]
enum TaskConsoleOutputInner {
    Runtime(serial::SerialTaskOutput),
    RawHal,
}

impl Readiness for TaskConsoleOutput {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.poll_ready(q),
            TaskConsoleOutputInner::RawHal => IoEvents::OUT,
        }
    }
}

impl TaskConsoleOutput {
    /// Attempts to enqueue raw output bytes without blocking.
    ///
    /// Returns the number of bytes accepted, which may be less than
    /// `bytes.len()`, or `WouldBlock` when no progress is possible without
    /// waiting.
    pub fn try_write(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.try_write(bytes),
            TaskConsoleOutputInner::RawHal => {
                let Some(_output) = RAW_OUTPUT_LOCK.try_lock() else {
                    return Err(RuntimeError::WouldBlock);
                };
                let Some(_hardware) = RAW_HARDWARE_LOCK.try_lock_irqsave() else {
                    return Err(RuntimeError::WouldBlock);
                };
                ax_plat::console::write_bytes(bytes);
                Ok(bytes.len())
            }
        }
    }

    /// Writes every raw byte without line-ending translation, sleeping while
    /// the bounded output path is full.
    ///
    /// Returns the number of bytes accepted or an error if the console stops.
    pub fn write_all(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.write_all(bytes),
            TaskConsoleOutputInner::RawHal => {
                let _output = RAW_OUTPUT_LOCK.lock();
                let _hardware = RAW_HARDWARE_LOCK.lock_irqsave();
                ax_plat::console::write_bytes(bytes);
                Ok(bytes.len())
            }
        }
    }

    /// Writes every byte after expanding each line feed (`\n`) to CRLF
    /// (`\r\n`), sleeping while the bounded output path is full.
    ///
    /// The returned count is the number of input bytes consumed. Returns an
    /// error if the console stops or fails closed.
    pub fn write_text_all(&self, bytes: &[u8]) -> RuntimeResult<usize> {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.write_text_all(bytes),
            TaskConsoleOutputInner::RawHal => {
                let _output = RAW_OUTPUT_LOCK.lock();
                let _hardware = RAW_HARDWARE_LOCK.lock_irqsave();
                ax_plat::console::write_text_bytes(bytes);
                Ok(bytes.len())
            }
        }
    }

    /// Formats `args` and writes the resulting text with LF-to-CRLF
    /// translation, blocking as needed.
    ///
    /// Returns `fmt::Error` if the console stops while formatting is written.
    pub fn write_fmt(&self, args: fmt::Arguments<'_>) -> fmt::Result {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.write_fmt(args),
            TaskConsoleOutputInner::RawHal => {
                let _output = RAW_OUTPUT_LOCK.lock();
                let _hardware = RAW_HARDWARE_LOCK.lock_irqsave();
                RawHalWriter.write_fmt(args)
            }
        }
    }

    /// Waits until all previously submitted output and UART hardware are idle.
    ///
    /// A new task write submitted after this method returns is not covered by
    /// the drain. Returns an error if the console is stopped or failed closed.
    pub fn drain(&self) -> RuntimeResult {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.wait_idle(),
            TaskConsoleOutputInner::RawHal => {
                let _output = RAW_OUTPUT_LOCK.lock();
                let _hardware = RAW_HARDWARE_LOCK.lock_irqsave();
                Ok(())
            }
        }
    }

    /// Discards queued output that has not yet been transmitted.
    ///
    /// Synchronous consoles may have no pending queue and treat this as a
    /// no-op. Returns an error if a runtime-backed console is stopped or its
    /// backend cannot discard pending transmit data.
    pub fn discard_pending(&self) -> RuntimeResult {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.discard_pending(),
            TaskConsoleOutputInner::RawHal => {
                let _output = RAW_OUTPUT_LOCK.lock();
                let _hardware = RAW_HARDWARE_LOCK.lock_irqsave();
                Ok(())
            }
        }
    }

    /// Serializes an optional drain/configuration transaction with all writers.
    pub fn reconfigure(
        &self,
        config: Option<serial::Config>,
        drain: bool,
        publish: impl FnOnce(),
    ) -> RuntimeResult {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.reconfigure(config, drain, publish),
            TaskConsoleOutputInner::RawHal => {
                let _output = RAW_OUTPUT_LOCK.lock();
                let _hardware = RAW_HARDWARE_LOCK.lock_irqsave();
                if config.is_some() {
                    return Err(RuntimeError::OperationNotSupported);
                }
                let _ = drain;
                publish();
                Ok(())
            }
        }
    }

    /// Returns the readiness source used to observe output readiness.
    ///
    /// Runtime-backed outputs signal it when output space becomes available or
    /// the output path reports a hangup or error.
    pub fn poll_source(&self) -> Arc<Source> {
        match &self.inner {
            TaskConsoleOutputInner::Runtime(inner) => inner.poll_source(),
            TaskConsoleOutputInner::RawHal => raw_output_source(),
        }
    }
}

fn raw_output_source() -> Arc<Source> {
    RAW_OUTPUT_SOURCE
        .call_once(|| Arc::new(Source::new()))
        .clone()
}

struct RawHalWriter;

impl Write for RawHalWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        ax_plat::console::write_text_bytes(text.as_bytes());
        Ok(())
    }
}

/// One complete record produced by the shared kernel logger.
pub struct ConsoleLogRecord {
    inner: serial::LogRecord,
}

impl ConsoleLogRecord {
    /// Application routing tag for raw output; absent for kernel logs/prints.
    pub fn output_tag(&self) -> Option<u128> {
        match self.inner.kind() {
            serial::LogRecordKind::Output(tag) => Some(tag),
            _ => None,
        }
    }

    /// Returns the complete encoded record bytes, including any structured
    /// prefix or truncation marker.
    pub fn bytes(&self) -> &[u8] {
        self.inner.bytes()
    }

    /// Returns the zero-based index of the CPU that produced a kernel record.
    ///
    /// Application output records written through `write_output` report `0`.
    pub fn cpu_id(&self) -> usize {
        self.inner.cpu_id()
    }

    /// Returns the monotonic publication timestamp in nanoseconds for kernel
    /// records.
    ///
    /// Application output records written through `write_output` report `0`.
    pub fn timestamp_nanos(&self) -> u64 {
        self.inner.timestamp_nanos()
    }

    /// Returns the scheduler task ID of the publisher for kernel records, or
    /// `None` when no task was available or the record is application output.
    pub fn task_id(&self) -> Option<u64> {
        self.inner.task_id()
    }

    /// Returns whether a kernel record exceeded the fixed buffer and was
    /// truncated with a marker.
    ///
    /// Chunked application output records always return `false`.
    pub fn is_truncated(&self) -> bool {
        self.inner.is_truncated()
    }

    /// Returns whether this record is a structured kernel log rather than raw
    /// kernel print or application output.
    pub fn is_log(&self) -> bool {
        self.inner.kind() == serial::LogRecordKind::Log
    }
}

/// Records discarded because the subscriber did not keep up.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConsoleLogDropReport {
    /// Number of records dropped because the subscription queue was full.
    pub records: usize,
    /// Total source bytes represented by the dropped records.
    pub source_bytes: usize,
}

/// Unique optional complete-record log subscription.
pub struct ConsoleLogSubscription {
    inner: serial::SerialLogSubscription,
}

impl ConsoleLogSubscription {
    /// Returns the task-context waker paired with [`Self::wait_readable_until`].
    /// Publish external readiness before waking; the waker retains the runtime,
    /// but does not keep this log subscription active.
    pub fn event_waker(&self) -> Waker {
        self.inner.event_waker()
    }

    /// Waits without a timer for a record, drop report, or external readiness.
    ///
    /// `ready` follows the non-consuming publish-before-wake contract of
    /// [`TaskConsoleInput::wait_event_until`]. Shutdown remains an error.
    pub fn wait_readable_until(&self, ready: impl Fn() -> bool) -> RuntimeResult {
        self.inner.wait_readable_until(ready)
    }

    /// Enqueues raw bytes alongside kernel records in publication order.
    ///
    /// `tag` is opaque to the runtime and identifies the application stream and
    /// its generation. Adjacent writes with the same tag may coalesce. This
    /// operation allocates nothing and never sleeps. A full queue rejects the
    /// entire write with `WouldBlock`; the producer retains ownership and must
    /// retry instead of reporting the bytes as dropped host logs.
    pub fn write_output(&self, tag: u128, bytes: &[u8]) -> RuntimeResult {
        self.inner.write_output(tag, bytes)
    }

    /// Removes the oldest available complete record without blocking.
    ///
    /// Returns `None` when the subscription queue has no record.
    pub fn try_read(&self) -> Option<ConsoleLogRecord> {
        self.inner
            .try_read()
            .map(|inner| ConsoleLogRecord { inner })
    }

    /// Returns and resets the counters for records and source bytes dropped
    /// because the subscription queue was full.
    pub fn dropped(&self) -> ConsoleLogDropReport {
        let (records, source_bytes) = self.inner.dropped();
        ConsoleLogDropReport {
            records,
            source_bytes,
        }
    }

    /// Blocks until a complete record or drop report is available, or until
    /// the runtime stops.
    ///
    /// Returns an error if the console runtime was stopped or failed closed.
    pub fn wait_readable(&self) -> RuntimeResult {
        self.inner.wait_readable()
    }
}

fn assign_tty_numbers(alias_indices: &[Option<usize>]) -> alloc::vec::Vec<Option<usize>> {
    let mut assigned = alloc::vec![None; alias_indices.len()];
    let mut used = alloc::vec::Vec::new();

    for (device_index, alias) in alias_indices.iter().copied().enumerate() {
        let Some(number) = alias else {
            continue;
        };
        if used.contains(&number) {
            continue;
        }
        assigned[device_index] = Some(number);
        used.push(number);
    }

    let mut next = 0usize;
    for number in &mut assigned {
        if number.is_some() {
            continue;
        }
        while used.contains(&next) {
            next += 1;
        }
        *number = Some(next);
        used.push(next);
    }
    assigned
}

#[cfg(test)]
mod tests {
    use ax_plat::console::{ConsoleDeviceIdError, ConsoleSelection, SerialAddress};

    use super::{
        ACTIVATION, ConsoleActivation, ConsoleStart, ConsoleUnavailable, assign_tty_numbers,
        cold_console_config, console_start, inactive_console_error, output, raw_hal_activation,
        select_candidate, take_input,
    };
    use crate::RuntimeError;

    #[test]
    fn tty_numbering_preserves_aliases_and_fills_gaps() {
        assert_eq!(
            assign_tty_numbers(&[Some(0), None, Some(2), None]),
            [Some(0), Some(1), Some(2), Some(3)]
        );
        assert_eq!(
            assign_tty_numbers(&[Some(1), Some(1), None]),
            [Some(1), Some(0), Some(2)]
        );
    }

    #[test]
    fn firmware_device_id_wins_over_ttys0() {
        let tty_s0 = ax_plat::console::ConsoleDeviceId(10);
        let tty_s1 = ax_plat::console::ConsoleDeviceId(11);
        let numbers = assign_tty_numbers(&[Some(1), None]);
        let candidates = [(tty_s1, numbers[0]), (tty_s0, numbers[1])];
        assert_eq!(
            select_candidate(&candidates, Ok(ConsoleSelection::Device(tty_s1))),
            Ok((0, 1))
        );
        for (number, index) in [(0, 1), (1, 0)] {
            assert_eq!(
                select_candidate(&candidates, Ok(ConsoleSelection::TtyS(number))),
                Ok((index, number))
            );
        }
        assert_eq!(
            select_candidate(&candidates, Ok(ConsoleSelection::TtyS(9))),
            Err(ConsoleUnavailable::SelectedDeviceNotFound)
        );
    }

    #[test]
    fn only_not_specified_falls_back_to_ttys0() {
        let tty_s0 = ax_plat::console::ConsoleDeviceId(10);
        let candidates = [(tty_s0, Some(0))];
        assert_eq!(
            select_candidate(&candidates, Err(ConsoleDeviceIdError::NotSpecified)),
            Ok((0, 0))
        );
        assert_eq!(
            select_candidate(&candidates, Err(ConsoleDeviceIdError::NoHardwareDevice)),
            Err(ConsoleUnavailable::NoHardwareSelected)
        );
        assert_eq!(
            select_candidate(&candidates, Err(ConsoleDeviceIdError::DeviceNotFound)),
            Err(ConsoleUnavailable::SelectedDeviceNotFound)
        );
    }

    #[test]
    fn missing_hardware_and_ttys0_are_unavailable_for_runtime_selection() {
        let tty_s1 = ax_plat::console::ConsoleDeviceId(11);
        assert_eq!(
            select_candidate(
                &[(tty_s1, Some(1))],
                Err(ConsoleDeviceIdError::NotSpecified)
            ),
            Err(ConsoleUnavailable::NoTtyS0Fallback)
        );
        assert_eq!(
            select_candidate(&[], Err(ConsoleDeviceIdError::NotSpecified)),
            Err(ConsoleUnavailable::NoSerialDevice)
        );
    }

    #[test]
    fn adopts_only_the_mmio_or_port_that_the_early_console_owns() {
        let uart = SerialAddress::Mmio(0x1008);
        assert_eq!(console_start(Some(uart), uart), Ok(ConsoleStart::Adopt));
        assert_eq!(console_start(None, uart), Ok(ConsoleStart::Configure));
        for other in [SerialAddress::Mmio(0x1000), SerialAddress::Port(0x1008)] {
            assert_eq!(
                console_start(Some(uart), other),
                Err(ConsoleUnavailable::EarlyUartMismatch)
            );
        }
    }

    #[test]
    fn independent_console_start_programs_the_line() {
        use rdif_serial::{DataBits, Parity, StopBits};

        for (hint, expected_baudrate) in [(0, 115_200), (1_500_000, 1_500_000)] {
            let config = cold_console_config(hint);
            assert_eq!(config.baudrate, Some(expected_baudrate));
            assert_eq!(config.data_bits, Some(DataBits::Eight));
            assert_eq!(config.stop_bits, Some(StopBits::One));
            assert_eq!(config.parity, Some(Parity::None));
        }
    }

    #[test]
    fn unavailable_runtime_selection_keeps_the_raw_hal_owner() {
        for reason in [
            ConsoleUnavailable::NoSerialDevice,
            ConsoleUnavailable::NoHardwareSelected,
            ConsoleUnavailable::SelectedDeviceNotFound,
            ConsoleUnavailable::NoTtyS0Fallback,
            ConsoleUnavailable::EarlyUartMismatch,
        ] {
            assert_eq!(
                raw_hal_activation(reason),
                ConsoleActivation::RawHal(reason)
            );
        }
    }

    #[test]
    fn failed_closed_console_never_falls_back_to_the_raw_hal() {
        assert_eq!(
            inactive_console_error(Some(ConsoleActivation::FailedClosed(
                ConsoleUnavailable::HandoffFailed,
            ))),
            RuntimeError::ConsoleFailedClosed
        );
        assert_eq!(
            inactive_console_error(Some(ConsoleActivation::RawHal(
                ConsoleUnavailable::NoSerialDevice,
            ))),
            RuntimeError::SerialNotStarted
        );
    }

    #[test]
    fn raw_hal_without_irq_does_not_fake_sleepable_input() {
        ACTIVATION.call_once(|| ConsoleActivation::RawHal(ConsoleUnavailable::NoSerialDevice));
        assert!(matches!(
            take_input(),
            Err(RuntimeError::OperationNotSupported)
        ));
        assert!(output().is_ok());
    }
}
