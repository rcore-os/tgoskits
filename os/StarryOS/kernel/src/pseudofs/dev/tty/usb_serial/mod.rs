//! USB serial TTY device construction, shared backend state, and `TtyRead` /
//! `TtyWrite` adapters.
//!
//! # Lock ordering
//! 1. `Tty::write_lock` (user writes only; never acquired by TX worker, echo,
//!    flush, drain, termios update, or teardown)
//! 2. `Terminal::termios_update` (never acquired by `Tty::poll` or TX wakers;
//!    `Tty::ldisc` is dropped before `discard_output`)
//! 3. `UsbSerialBackendState::output_lock` (serializes `bulk_out`, `drain`,
//!    `discard_output`, and `update_termios`; never acquired by `with_tx`,
//!    `try_write_echo`, or RX teardown)
//! 4. `UsbSerialBackendState::session` (session lifecycle, generation checks,
//!    and RX worker ownership; never held across hardware drop or `wake_all`)
//! 5. `UsbSerialBackendState::rx_queue` / `UsbSerialBackendState::tx_queue`
//!    (innermost leaf spinlocks; never nested with each other, and never held
//!    across USB I/O, heap allocation, or `PollSet::wake`)

mod backend;
mod rx;
mod session;
#[cfg(all(test, not(axtest)))]
mod tests;
mod tx;

use alloc::{boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize};

use ax_lazyinit::LazyLock;
use ax_sync::Mutex;
use axpoll_set::PollSet;

use self::{
    backend::{UsbSerialPortInfo, find_usb_serial_port},
    rx::RxQueueState,
    session::SessionState,
    tx::TxQueueState,
};
use super::{
    Tty,
    terminal::{
        Terminal,
        ldisc::{ProcessMode, TtyConfig, TtyRead, TtyWrite, TxWindow, TxWriteSession},
        termios::Termios2,
    },
};
use crate::{
    StarryError, StarryResult,
    pseudofs::usbfs::{self, UsbDeviceHandle},
    sync::RawSpinLock,
};

pub type UsbSerialTtyDriver = Tty<UsbSerialReader, UsbSerialWriter>;

// The devfs entry is static for now: /dev/ttyUSB0 is always present and lazily
// attaches to the first supported USB serial adapter when the tty is opened.
const USB_SERIAL_PORTS: usize = 1;
const USB_SERIAL_DEFAULT_BAUDRATE: u32 = 115_200;
const USB_SERIAL_RX_CHUNK: usize = 64;
const USB_SERIAL_TX_CHUNK: usize = 256;
const USB_SERIAL_RX_QUEUE_CAP: usize = 4096;
const USB_SERIAL_TX_QUEUE_CAP: usize = 4096;

static USB_SERIAL_TTYS: LazyLock<Vec<Arc<UsbSerialTtyDriver>>> = LazyLock::new(|| {
    (0..USB_SERIAL_PORTS)
        .map(new_usb_serial_tty)
        .collect::<Vec<_>>()
});

/// Hardware-boundary transport operations for one attached USB serial session.
///
/// Production sessions wrap `UsbDeviceHandle` + `UsbSerialPortInfo`; host unit
/// tests inject a deterministic blocking transport to verify async backpressure,
/// short transfers, faults, reconnects, and session isolation.
pub(super) trait UsbSerialSessionOps: Send + Sync {
    fn bulk_in(&self, buf: &mut [u8]) -> StarryResult<usize>;
    fn bulk_out(&self, buf: &[u8]) -> StarryResult<usize>;
    fn set_baud(&self, baudrate: u32) -> StarryResult<()>;
}

pub(super) trait UsbSerialPortProvider: Send + Sync {
    fn attach(&self, index: usize, baudrate: u32) -> StarryResult<Arc<dyn UsbSerialSessionOps>>;
}

pub(super) trait UsbWorkerSpawner: Send + Sync {
    /// Returns `true` if an RX worker was spawned to drive deferred teardown.
    fn spawn_rx(&self, task: Box<dyn FnOnce() + Send + 'static>) -> bool;
    fn spawn_tx(&self, task: Box<dyn FnOnce() + Send + 'static>);
}

struct HardwareUsbSession {
    handle: UsbDeviceHandle,
    port: UsbSerialPortInfo,
}

impl UsbSerialSessionOps for HardwareUsbSession {
    fn bulk_in(&self, buf: &mut [u8]) -> StarryResult<usize> {
        self.handle.bulk_in(self.port.bulk_in(), buf)
    }

    fn bulk_out(&self, buf: &[u8]) -> StarryResult<usize> {
        self.handle.bulk_out(self.port.bulk_out(), buf)
    }

    fn set_baud(&self, baudrate: u32) -> StarryResult<()> {
        self.port.set_baud(&self.handle, baudrate)
    }
}

impl Drop for HardwareUsbSession {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(self.port.interface());
    }
}

struct HardwareUsbProvider;

impl UsbSerialPortProvider for HardwareUsbProvider {
    fn attach(&self, index: usize, baudrate: u32) -> StarryResult<Arc<dyn UsbSerialSessionOps>> {
        let port = find_usb_serial_port(index).ok_or(StarryError::NoSuchDevice)?;
        let handle = usbfs::acquire_usb_device(port.bus_num, port.device_num)?;
        handle.claim_interface(port.interface(), 0)?;
        if let Err(err) = port.init(&handle, baudrate) {
            let _ = handle.release_interface(port.interface());
            return Err(err);
        }
        info!(
            "usb-serial: ttyUSB{} attached to {} device {}:{} iface {} in={:#04x} out={:#04x}",
            index,
            port.name(),
            port.bus_num,
            port.device_num,
            port.interface(),
            port.bulk_in(),
            port.bulk_out()
        );
        Ok(Arc::new(HardwareUsbSession { handle, port }))
    }
}

struct KernelWorkerSpawner;

impl UsbWorkerSpawner for KernelWorkerSpawner {
    fn spawn_rx(&self, task: Box<dyn FnOnce() + Send + 'static>) -> bool {
        crate::task::kernel_thread_builder("usb-serial-rx".to_string())
            .spawn(task)
            .expect("failed to spawn kernel thread");
        true
    }

    fn spawn_tx(&self, task: Box<dyn FnOnce() + Send + 'static>) {
        crate::task::kernel_thread_builder("usb-serial-tx".to_string())
            .spawn(task)
            .expect("failed to spawn kernel thread");
    }
}

pub(super) struct UsbSerialBackendState {
    index: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
    // Owns the usbfs lease, claimed interface, and generation lifecycle
    // transitions (`Detached` / `Active(G)` / `Closing(G)` + `rx_worker_gen`).
    session: Mutex<SessionState>,
    next_session_gen: AtomicU64,
    baudrate: AtomicU32,
    started: AtomicBool,
    tx_worker_started: AtomicBool,
    rx_queue: RawSpinLock<RxQueueState>,
    tx_queue: RawSpinLock<TxQueueState>,
    dropped_rx: AtomicUsize,
    input_source: Arc<PollSet>,
    output_source: Arc<PollSet>,
    output_lock: Mutex<()>,
    #[cfg(all(test, not(axtest)))]
    on_before_fail_tx: std::sync::Mutex<Option<session::SessionHook>>,
    #[cfg(all(test, not(axtest)))]
    on_after_take_closing: std::sync::Mutex<Option<session::SessionHook>>,
}

#[derive(Clone)]
pub struct UsbSerialReader {
    backend: Arc<UsbSerialBackendState>,
}

#[derive(Clone)]
pub struct UsbSerialWriter {
    backend: Arc<UsbSerialBackendState>,
}

pub fn usb_serial_tty(index: usize) -> Option<Arc<UsbSerialTtyDriver>> {
    USB_SERIAL_TTYS.get(index).cloned()
}

impl UsbSerialTtyDriver {
    pub fn usb_serial_number(&self) -> usize {
        self.writer.backend.index
    }
}

fn new_usb_serial_backend(
    index: usize,
    queue_cap: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
) -> Arc<UsbSerialBackendState> {
    Arc::new(UsbSerialBackendState {
        index,
        provider,
        spawner,
        session: Mutex::new_initialized(SessionState::new()),
        next_session_gen: AtomicU64::new(0),
        baudrate: AtomicU32::new(USB_SERIAL_DEFAULT_BAUDRATE),
        started: AtomicBool::new(false),
        tx_worker_started: AtomicBool::new(false),
        rx_queue: RawSpinLock::new(RxQueueState::new()),
        tx_queue: RawSpinLock::new(TxQueueState::new(queue_cap)),
        dropped_rx: AtomicUsize::new(0),
        input_source: Arc::new(PollSet::new()),
        output_source: Arc::new(PollSet::new()),
        output_lock: Mutex::new_initialized(()),
        #[cfg(all(test, not(axtest)))]
        on_before_fail_tx: std::sync::Mutex::new(None),
        #[cfg(all(test, not(axtest)))]
        on_after_take_closing: std::sync::Mutex::new(None),
    })
}

fn new_usb_serial_tty(index: usize) -> Arc<UsbSerialTtyDriver> {
    let backend = new_usb_serial_backend(
        index,
        USB_SERIAL_TX_QUEUE_CAP,
        Arc::new(HardwareUsbProvider),
        Arc::new(KernelWorkerSpawner),
    );

    let terminal = Arc::new(Terminal::default());
    *terminal.termios.lock() = Arc::new(Termios2::default_b115200());
    Tty::new(
        terminal,
        super::TtyOrigin::Hardware,
        TtyConfig {
            reader: UsbSerialReader {
                backend: backend.clone(),
            },
            writer: UsbSerialWriter {
                backend: backend.clone(),
            },
            process_mode: ProcessMode::InterruptDriven {
                input: backend.input_source.clone(),
                output: Some(backend.output_source.clone()),
            },
        },
    )
}

#[cfg(all(test, not(axtest)))]
pub(super) fn new_test_usb_serial_writer(
    queue_cap: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
) -> (UsbSerialWriter, Arc<UsbSerialBackendState>) {
    let (_reader, writer, backend) = new_test_usb_serial_pair(queue_cap, provider, spawner);
    (writer, backend)
}

#[cfg(all(test, not(axtest)))]
pub(super) fn new_test_usb_serial_pair(
    queue_cap: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
) -> (UsbSerialReader, UsbSerialWriter, Arc<UsbSerialBackendState>) {
    let backend = new_usb_serial_backend(0, queue_cap, provider, spawner);
    (
        UsbSerialReader {
            backend: backend.clone(),
        },
        UsbSerialWriter {
            backend: backend.clone(),
        },
        backend,
    )
}

impl TtyRead for UsbSerialReader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        self.read_with_session(buf).0
    }

    fn read_with_session(&mut self, buf: &mut [u8]) -> (usize, TxWriteSession) {
        self.backend.drain_rx_with_session(buf)
    }

    fn discard_input(&mut self) -> StarryResult<()> {
        self.backend.discard_rx();
        Ok(())
    }
}

impl TtyWrite for UsbSerialWriter {
    fn open(&self) -> StarryResult<()> {
        self.backend.ensure_started()
    }

    fn capture_write_session(&self) -> TxWriteSession {
        self.backend.capture_write_session()
    }

    fn with_tx<R>(
        &self,
        session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> StarryResult<R> {
        self.backend.with_tx(session, f)
    }

    fn poll_write(&self) -> bool {
        self.backend.poll_write()
    }

    fn tx_poll_source(&self) -> Option<Arc<PollSet>> {
        Some(Arc::clone(&self.backend.output_source))
    }

    fn tx_faulted(&self) -> bool {
        self.backend.tx_faulted()
    }

    fn drain(&self) -> StarryResult<()> {
        self.backend.drain_tx()
    }

    fn discard_output(&self) -> StarryResult<()> {
        self.backend.discard_tx_output()
    }

    fn termios_changed(&self, old: &Termios2, new: &Termios2) -> StarryResult<()> {
        let Some(new_baud) = new.baudrate() else {
            return Ok(());
        };
        if old.baudrate() == Some(new_baud) {
            return Ok(());
        }
        self.backend.set_baudrate(new_baud)
    }

    fn update_termios(
        &self,
        old: &Termios2,
        new: &Termios2,
        drain: bool,
        publish: &mut dyn FnMut(),
    ) -> StarryResult<()> {
        self.backend
            .update_termios_tx(old, new, drain, publish, || self.termios_changed(old, new))
    }
}
