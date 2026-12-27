use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_lazyinit::LazyLock;
use ax_runtime::{
    console::{self, TaskConsoleInput, TaskConsoleOutput},
    serial::{
        Config, DataBits, Parity, RxItem, SerialRuntimeHandle, SerialRxSubscription,
        SerialTaskOutput, StopBits,
    },
};
#[cfg(target_arch = "riscv32")]
use ax_runtime::{irq::FixedIrqWorkerSignal, serial::RxFlag};
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{
    Tty,
    terminal::{
        Terminal,
        ldisc::{ProcessMode, TtyConfig, TtyRead, TtyWrite},
        termios::{Termios2, TermiosParity},
    },
};
use crate::{StarryError, StarryResult, device::DeviceDriver, sync::Mutex};

pub type SerialTtyDriver = Tty<SerialReader, SerialWriter>;

const SERIAL_RX_DRAIN_CHUNK: usize = 256;
const SERIAL_SYNC_ECHO_LIMIT: usize = 256;
#[cfg(target_arch = "riscv32")]
const SERIAL_DEFAULT_BAUDRATE: u32 = ax_driver::serial::esp32_poll::CONSOLE_BAUDRATE;
#[cfg(not(target_arch = "riscv32"))]
const SERIAL_DEFAULT_BAUDRATE: u32 = 115_200;

pub struct SerialTtyEntry {
    number: usize,
    tty: Arc<SerialTtyDriver>,
    backend: Arc<SerialBackend>,
}

impl SerialTtyEntry {
    pub fn number(&self) -> usize {
        self.number
    }

    pub fn tty(&self) -> Arc<SerialTtyDriver> {
        self.tty.clone()
    }
}

struct SerialRegistry {
    entries: Vec<SerialTtyEntry>,
    console_index: Option<usize>,
}

/// Transmit path of a serial tty: a runtime UART or the platform HAL console.
enum SerialOutput {
    Runtime(SerialTaskOutput),
    HalConsole(TaskConsoleOutput),
}

impl SerialOutput {
    fn try_write(&self, buf: &[u8]) -> ax_runtime::RuntimeResult<usize> {
        match self {
            Self::Runtime(output) => output.try_write(buf),
            Self::HalConsole(output) => output.try_write(buf),
        }
    }

    fn write_all(&self, buf: &[u8]) -> ax_runtime::RuntimeResult<usize> {
        match self {
            Self::Runtime(output) => output.write_all(buf),
            Self::HalConsole(output) => output.write_all(buf),
        }
    }

    fn wait_idle(&self) -> ax_runtime::RuntimeResult {
        match self {
            Self::Runtime(output) => output.wait_idle(),
            Self::HalConsole(output) => output.drain(),
        }
    }

    fn discard_pending(&self) -> ax_runtime::RuntimeResult {
        match self {
            Self::Runtime(output) => output.discard_pending(),
            Self::HalConsole(output) => output.discard_pending(),
        }
    }

    fn reconfigure(
        &self,
        config: Option<Config>,
        drain: bool,
        publish: impl FnOnce(),
    ) -> ax_runtime::RuntimeResult {
        match self {
            Self::Runtime(output) => output.reconfigure(config, drain, publish),
            Self::HalConsole(output) => output.reconfigure(config, drain, publish),
        }
    }
}

struct SerialBackend {
    name: String,
    tty_name: String,
    number: usize,
    runtime: Option<SerialRuntimeHandle>,
    output: SerialOutput,
    input: SerialInput,
    is_console: bool,
    lifecycle_lock: Mutex<()>,
    started: AtomicBool,
}

enum SerialInput {
    Console(TaskConsoleInput),
    Port(SerialRxSubscription),
    /// Polled UART receive FIFO whose poll source is woken by a kernel task.
    #[cfg(target_arch = "riscv32")]
    Uart {
        source: Arc<axpoll_set::PollSet>,
    },
    /// No hardware input queue exists.
    None,
}

impl SerialInput {
    fn capability(&self) -> &'static str {
        match self {
            Self::Console(_) => "RX input",
            Self::Port(_) => "RX input",
            #[cfg(target_arch = "riscv32")]
            Self::Uart { .. } => "UART RX IRQ input",
            Self::None => "output only",
        }
    }

    fn drain(&self, out: &mut [RxItem]) -> usize {
        match self {
            Self::Console(input) => input.try_read(out),
            Self::Port(input) => input.drain(out),
            #[cfg(target_arch = "riscv32")]
            Self::Uart { .. } => {
                let mut bytes = [0u8; SERIAL_RX_DRAIN_CHUNK];
                let limit = out.len().min(bytes.len());
                let count = ax_driver::serial::esp32_poll::read_rx(&mut bytes[..limit]);
                for (slot, byte) in out.iter_mut().zip(&bytes[..count]) {
                    *slot = RxItem::Byte {
                        byte: *byte,
                        flag: RxFlag::Normal,
                    };
                }
                ax_driver::serial::esp32_poll::enable_rx_irq();
                count
            }
            Self::None => 0,
        }
    }

    fn discard_pending(&self) -> ax_runtime::RuntimeResult {
        match self {
            Self::Console(input) => input.discard_pending(),
            Self::Port(input) => input.discard_pending(),
            #[cfg(target_arch = "riscv32")]
            Self::Uart { .. } => {
                ax_driver::serial::esp32_poll::disable_rx_irq();
                ax_driver::serial::esp32_poll::discard_rx();
                ax_driver::serial::esp32_poll::enable_rx_irq();
                Ok(())
            }
            Self::None => Ok(()),
        }
    }

    fn poll_source(&self) -> Arc<axpoll_set::PollSet> {
        match self {
            Self::Console(input) => input.poll_source(),
            Self::Port(input) => input.poll_source(),
            #[cfg(target_arch = "riscv32")]
            Self::Uart { source } => source.clone(),
            Self::None => Arc::new(axpoll_set::PollSet::new()),
        }
    }
}

struct NoConsole;

impl DeviceDriver for NoConsole {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::NoSuchDevice)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::NoSuchDevice)
    }

    fn ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        Err(VfsError::NoSuchDevice)
    }

    fn open(&self, _exclusive: bool) -> VfsResult<()> {
        Err(VfsError::NoSuchDevice)
    }
}

#[derive(Clone)]
pub struct SerialReader {
    backend: Arc<SerialBackend>,
}

#[derive(Clone)]
pub struct SerialWriter {
    backend: Arc<SerialBackend>,
}

static SERIAL_REGISTRY: LazyLock<SerialRegistry> = LazyLock::new(SerialRegistry::discover);

pub fn serial_tty_entries() -> &'static [SerialTtyEntry] {
    &SERIAL_REGISTRY.entries
}

impl SerialTtyDriver {
    pub fn serial_number(&self) -> usize {
        self.writer.backend.number
    }
}

pub fn console_device() -> Arc<dyn DeviceDriver> {
    SERIAL_REGISTRY
        .console_index
        .and_then(|index| SERIAL_REGISTRY.entries.get(index))
        .map(|entry| entry.tty() as Arc<dyn DeviceDriver>)
        .unwrap_or_else(|| Arc::new(NoConsole))
}

pub fn arm_console_irq() {
    if let Some(index) = SERIAL_REGISTRY.console_index
        && let Some(entry) = SERIAL_REGISTRY.entries.get(index)
    {
        let _ = entry.backend.ensure_started();
    }
}

impl SerialRegistry {
    fn discover() -> Self {
        let serials = ax_runtime::serial::runtimes();

        let mut entries = Vec::new();
        for serial in serials.iter().cloned() {
            let Some(number) = console::tty_number(&serial) else {
                warn!(
                    "Skipping serial device {} at {} because ttyS number could not be assigned",
                    serial.info().name,
                    serial.info().firmware_path
                );
                continue;
            };
            match new_serial_tty(number, serial) {
                Ok(entry) => entries.push(entry),
                Err(err) => warn!("Skipping ttyS{number}: {err:?}"),
            }
        }
        entries.sort_by_key(|entry| entry.number);

        let mut console_index = entries.iter().position(|entry| entry.backend.is_console);
        if console_index.is_none() {
            let number = entries
                .iter()
                .map(|entry| entry.number + 1)
                .max()
                .unwrap_or(0);
            match new_hal_console_tty(number) {
                Ok(entry) => {
                    warn!(
                        "No active runtime console; /dev/console uses the HAL console ({})",
                        entry.backend.input.capability()
                    );
                    entries.push(entry);
                    console_index = Some(entries.len() - 1);
                }
                Err(err) => warn!("HAL console fallback unavailable: {err:?}"),
            }
        }
        if let Some(index) = console_index {
            let entry = &entries[index];
            let number = entry.number;
            if entry.backend.runtime.is_some() {
                info!("/dev/console bound to runtime console ttyS{number}");
            } else {
                info!(
                    "/dev/console bound to HAL console ttyS{number} ({})",
                    entry.backend.input.capability()
                );
            }
        } else {
            warn!("/dev/console has no serial TTY binding");
        }

        Self {
            entries,
            console_index,
        }
    }
}

fn new_serial_tty(number: usize, runtime: SerialRuntimeHandle) -> StarryResult<SerialTtyEntry> {
    let tty_name = format!("ttyS{number}");
    let info = runtime.info().clone();
    let name = info.name.clone();
    let is_console = console::is_active(&runtime);
    let input = if is_console {
        SerialInput::Console(console::take_input()?)
    } else {
        SerialInput::Port(
            runtime
                .take_rx_subscription()
                .ok_or(StarryError::BadState)?,
        )
    };
    let input_capability = input.capability();
    let output = runtime.task_output();
    let input_source = input.poll_source();
    let output_source = output.poll_source();
    let baudrate = if is_console {
        runtime
            .startup_baudrate()
            .map_or(info.initial_baudrate, core::num::NonZeroU32::get)
    } else {
        startup_baudrate(info.initial_baudrate)
    };
    let backend = Arc::new(SerialBackend {
        name,
        tty_name: tty_name.clone(),
        number,
        runtime: Some(runtime),
        output: SerialOutput::Runtime(output),
        input,
        is_console,
        lifecycle_lock: Mutex::new(()),
        started: AtomicBool::new(is_console),
    });

    let terminal = Arc::new(if baudrate == 0 {
        Terminal::default()
    } else {
        Terminal::new(Termios2::default_with_baudrate(baudrate))
    });
    let entry_backend = backend.clone();
    let tty = Tty::new(
        terminal,
        super::TtyOrigin::Hardware,
        TtyConfig {
            reader: SerialReader {
                backend: backend.clone(),
            },
            writer: SerialWriter { backend },
            process_mode: ProcessMode::InterruptDriven {
                input: input_source,
                output: Some(output_source),
            },
        },
    );
    info!(
        "{} registered: path={}, alias={:?}, paddr={:#x}, irq={:?}, input={}",
        tty_name, info.firmware_path, info.alias_index, info.paddr, info.irq, input_capability,
    );
    Ok(SerialTtyEntry {
        number,
        tty,
        backend: entry_backend,
    })
}

fn new_hal_console_tty(number: usize) -> StarryResult<SerialTtyEntry> {
    let output = console::output()?;
    #[cfg(target_arch = "riscv32")]
    let input = new_uart_irq_input();
    #[cfg(not(target_arch = "riscv32"))]
    let input = SerialInput::None;
    let input_capability = input.capability();
    let input_source = input.poll_source();
    let output_source = output.poll_source();
    let tty_name = format!("ttyS{number}");
    let backend = Arc::new(SerialBackend {
        name: String::from("hal-console"),
        tty_name: tty_name.clone(),
        number,
        runtime: None,
        output: SerialOutput::HalConsole(output),
        input,
        is_console: true,
        lifecycle_lock: Mutex::new(()),
        started: AtomicBool::new(true),
    });
    let terminal = Arc::new(Terminal::new(Termios2::default_with_baudrate(
        SERIAL_DEFAULT_BAUDRATE,
    )));
    let entry_backend = backend.clone();
    let tty = Tty::new(
        terminal,
        super::TtyOrigin::Hardware,
        TtyConfig {
            reader: SerialReader {
                backend: backend.clone(),
            },
            writer: SerialWriter { backend },
            process_mode: ProcessMode::InterruptDriven {
                input: input_source,
                output: Some(output_source),
            },
        },
    );
    info!("{tty_name} registered: path=hal-console, alias=None, input={input_capability}");
    Ok(SerialTtyEntry {
        number,
        tty,
        backend: entry_backend,
    })
}

#[cfg(target_arch = "riscv32")]
fn new_uart_irq_input() -> SerialInput {
    use ax_runtime::hal::irq::{
        CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqId, IrqReturn, enable_irq, free_irq, request_irq,
    };

    use ax_driver::serial::esp32_poll;

    // Mask and clear UART0 before registering the CLIC input so stale FIFO
    // status cannot fire the handler before the worker exists.
    esp32_poll::mask_rx_irq();
    let source = Arc::new(axpoll_set::PollSet::new());
    let signal = Arc::new(FixedIrqWorkerSignal::new());
    let irq_signal = signal.clone();
    let request = uart_irq_request(move |_context| {
        // Mask the UART source before notifying so the level-triggered CLIC
        // input deasserts; the tty reader drains the FIFO and re-enables it.
        esp32_poll::disable_rx_irq();
        irq_signal.notify();
        IrqReturn::Handled
    });
    let irq = IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(esp32_poll::RX_IRQ_LINE));
    let handle = match request_irq(irq, request) {
        Ok(handle) => handle,
        Err(error) => {
            warn!("failed to request UART RX IRQ: {error:?}");
            return SerialInput::None;
        }
    };
    // The UART source is still masked, so enabling the CLIC input cannot fire
    // before the worker is spawned.
    if let Err(error) = enable_irq(handle) {
        warn!("failed to enable UART RX IRQ: {error:?}");
        let _ = free_irq(handle);
        return SerialInput::None;
    }

    let worker_source = source.clone();
    let result =
        crate::task::kernel_thread_builder(String::from("uart-rx-worker")).spawn(move || {
            loop {
                if signal.wait().is_err() {
                    continue;
                }
                // SAFETY: task-context wake after the IRQ published RX readiness.
                unsafe { worker_source.wake(axpoll::IoEvents::IN) };
            }
        });
    if let Err(error) = result {
        warn!("failed to spawn UART RX worker: {error:?}");
        esp32_poll::disable_rx_irq();
        let _ = free_irq(handle);
        return SerialInput::None;
    }
    esp32_poll::enable_rx_irq();
    SerialInput::Uart { source }
}

#[cfg(any(target_arch = "riscv32", test))]
fn uart_irq_request(
    handler: impl FnMut(ax_runtime::hal::irq::IrqContext) -> ax_runtime::hal::irq::IrqReturn
    + Send
    + 'static,
) -> ax_runtime::hal::irq::IrqRequest {
    use ax_runtime::hal::irq::{AutoEnable, IrqRequest};

    IrqRequest::new(handler).auto_enable(AutoEnable::No)
}

impl SerialBackend {
    fn ensure_started(&self) -> StarryResult<()> {
        if self.started.load(Ordering::Acquire) {
            return Ok(());
        }
        let _lifecycle = self.lifecycle_lock.lock();
        if self.started.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(runtime) = &self.runtime else {
            self.started.store(true, Ordering::Release);
            return Ok(());
        };
        let result = runtime
            .start(Config::new().baudrate(startup_baudrate(runtime.info().initial_baudrate)));
        if let Err(err) = result {
            warn!(
                "{} failed to start serial port {}: {:?}",
                self.tty_name, self.name, err
            );
            return Err(err.into());
        }
        self.started.store(true, Ordering::Release);
        Ok(())
    }

    fn drain_tx(&self) -> StarryResult<()> {
        self.ensure_started()?;
        Ok(self.output.wait_idle()?)
    }

    fn drain_rx(&self, out: &mut [RxItem]) -> usize {
        self.input.drain(out)
    }
}

fn startup_baudrate(current: u32) -> u32 {
    if current == 0 {
        SERIAL_DEFAULT_BAUDRATE
    } else {
        current
    }
}

fn serial_config_from_termios(termios: &Termios2) -> Config {
    let mut config = Config::new()
        .data_bits(match termios.data_bits() {
            5 => DataBits::Five,
            6 => DataBits::Six,
            7 => DataBits::Seven,
            _ => DataBits::Eight,
        })
        .stop_bits(if termios.stop_bits() == 2 {
            StopBits::Two
        } else {
            StopBits::One
        })
        .parity(match termios.parity() {
            TermiosParity::None => Parity::None,
            TermiosParity::Odd => Parity::Odd,
            TermiosParity::Even => Parity::Even,
            TermiosParity::Mark => Parity::Mark,
            TermiosParity::Space => Parity::Space,
        });
    if let Some(baudrate) = termios.baudrate() {
        config = config.baudrate(baudrate);
    }
    config
}

fn termios_requires_reconfigure(old: &Termios2, new: &Termios2) -> bool {
    old.baudrate() != new.baudrate()
        || old.data_bits() != new.data_bits()
        || old.stop_bits() != new.stop_bits()
        || old.parity() != new.parity()
}

impl TtyRead for SerialReader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        if !self.backend.started.load(Ordering::Acquire) {
            return 0;
        }

        let mut total = 0;
        let mut temp = [RxItem::default(); SERIAL_RX_DRAIN_CHUNK];

        while total < buf.len() {
            let limit = (buf.len() - total).min(temp.len());
            let read = self.backend.drain_rx(&mut temp[..limit]);
            if read == 0 {
                break;
            }
            for item in &temp[..read] {
                match *item {
                    RxItem::Byte { byte, .. } => {
                        buf[total] = byte;
                        total += 1;
                    }
                    RxItem::Overrun => {}
                }
            }
        }

        total
    }

    fn discard_input(&mut self) -> StarryResult<()> {
        Ok(self.backend.input.discard_pending()?)
    }
}

impl TtyWrite for SerialWriter {
    fn open(&self) -> StarryResult<()> {
        self.backend.ensure_started()
    }

    fn write(&self, buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        if self.backend.ensure_started().is_err() {
            return;
        }
        let _ = self.backend.output.write_all(buf);
    }

    fn try_write(&self, buf: &[u8]) -> usize {
        if buf.is_empty() {
            return 0;
        }
        if self.backend.ensure_started().is_err() {
            return 0;
        }
        self.backend.output.try_write(buf).unwrap_or(0)
    }

    fn flush_echo_before_input(&self) -> bool {
        true
    }

    fn max_sync_echo_bytes(&self) -> usize {
        SERIAL_SYNC_ECHO_LIMIT
    }

    fn drain(&self) -> StarryResult<()> {
        self.backend.drain_tx()
    }

    fn discard_output(&self) -> StarryResult<()> {
        self.backend.ensure_started()?;
        Ok(self.backend.output.discard_pending()?)
    }

    fn termios_changed(&self, old: &Termios2, new: &Termios2) -> StarryResult<()> {
        if !termios_requires_reconfigure(old, new) {
            return Ok(());
        }
        self.backend.ensure_started()?;
        Ok(self
            .backend
            .output
            .reconfigure(Some(serial_config_from_termios(new)), false, || {})?)
    }

    fn update_termios(
        &self,
        old: &Termios2,
        new: &Termios2,
        drain: bool,
        publish: &mut dyn FnMut(),
    ) -> StarryResult<()> {
        self.backend.ensure_started()?;
        let config =
            termios_requires_reconfigure(old, new).then(|| serial_config_from_termios(new));
        Ok(self.backend.output.reconfigure(config, drain, publish)?)
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn zero_hardware_baudrate_uses_runtime_default() {
        assert_eq!(super::startup_baudrate(0), super::SERIAL_DEFAULT_BAUDRATE);
        assert_eq!(super::startup_baudrate(1_500_000), 1_500_000);
    }

    #[test]
    fn uart_irq_request_waits_for_explicit_enable() {
        use ax_runtime::hal::irq::{AutoEnable, IrqReturn};

        let request = super::uart_irq_request(|_| IrqReturn::Handled);
        assert_eq!(request.auto_enable_mode(), AutoEnable::No);
    }
}
