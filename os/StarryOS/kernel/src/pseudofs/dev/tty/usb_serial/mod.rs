mod backend;

use alloc::{boxed::Box, collections::VecDeque, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use ax_lazyinit::LazyLock;
use ax_sync::Mutex;
use axfs_ng_vfs::VfsError;
use axpoll::IoEvents;
use axpoll_set::PollSet;

use self::backend::{UsbSerialPortInfo, find_usb_serial_port};
use super::{
    Tty,
    terminal::{
        Terminal,
        ldisc::{ProcessMode, TtyConfig, TtyRead, TtyWrite, TxWindow},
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

struct UsbSerialSession {
    generation: u64,
    ops: Arc<dyn UsbSerialSessionOps>,
}

/// Producer-domain TX queue and session-scoped status protected by `tx_queue`.
///
/// # Lock ordering
/// 1. `Tty::write_lock` (user writes only; never acquired by TX worker, echo,
///    flush, drain, termios update, or teardown)
/// 2. `Terminal::termios_update` (never acquired by `Tty::poll` or TX wakers;
///    `Tty::ldisc` is dropped before `discard_output`)
/// 3. `UsbSerialBackendState::output_lock` (serializes `bulk_out`, `drain`,
///    `discard_output`, and `update_termios`; never acquired by `with_tx` or
///    `try_write`)
/// 4. `UsbSerialBackendState::session` (session attach / identity check)
/// 5. `UsbSerialBackendState::tx_queue` (innermost leaf spinlock; never held
///    across USB I/O, heap allocation, or `PollSet::wake`)
#[derive(Clone, Copy)]
enum TxFault {
    Io,
    WriteZero,
    Vfs(VfsError),
}

impl TxFault {
    fn from_starry(err: &StarryError) -> Self {
        match err {
            StarryError::Io | StarryError::Vfs(VfsError::Io) => Self::Io,
            StarryError::WriteZero => Self::WriteZero,
            other => Self::Vfs(VfsError::from(StarryError::from(other.linux_errno()))),
        }
    }

    #[cfg(all(test, not(axtest)))]
    fn from_vfs(err: VfsError) -> Self {
        match err {
            VfsError::Io => Self::Io,
            other => Self::Vfs(other),
        }
    }

    fn into_starry(self) -> StarryError {
        match self {
            Self::Io => StarryError::Io,
            Self::WriteZero => StarryError::WriteZero,
            Self::Vfs(err) => StarryError::from(err),
        }
    }
}

struct TxQueueState {
    queue: VecDeque<u8>,
    queue_cap: usize,
    session_gen: u64,
    accepting: bool,
    faulted: bool,
    fault_err: Option<TxFault>,
    pause_count: usize,
    in_flight: bool,
}

impl TxQueueState {
    fn new(queue_cap: usize) -> Self {
        Self {
            // Pre-allocate the bounded ring once so `append_exact` never
            // invokes the allocator inside the IRQ-save spinlock.
            queue: VecDeque::with_capacity(queue_cap),
            queue_cap,
            session_gen: 0,
            accepting: false,
            faulted: false,
            fault_err: None,
            pause_count: 0,
            in_flight: false,
        }
    }

    fn fault_error(&self) -> StarryError {
        self.fault_err
            .map_or(StarryError::Io, TxFault::into_starry)
    }

    fn free_room(&self) -> usize {
        if !self.accepting || self.faulted || self.pause_count > 0 {
            return 0;
        }
        self.queue_cap.saturating_sub(self.queue.len())
    }
}

pub(super) struct UsbSerialBackendState {
    index: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
    // Owns the usbfs lease and claimed interface. Keeping this behind the tty
    // backend, instead of per open file, matches the current static devfs node
    // model and lets the RX/TX workers share one hardware session.
    session: Mutex<Option<Arc<UsbSerialSession>>>,
    next_session_gen: AtomicU64,
    baudrate: AtomicU32,
    started: AtomicBool,
    session_closing: AtomicBool,
    rx_worker_started: AtomicBool,
    tx_worker_started: AtomicBool,
    rx_queue: RawSpinLock<VecDeque<u8>>,
    tx_queue: RawSpinLock<TxQueueState>,
    dropped_rx: AtomicUsize,
    input_source: Arc<PollSet>,
    output_source: Arc<PollSet>,
    output_lock: Mutex<()>,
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
        session: Mutex::new(None),
        next_session_gen: AtomicU64::new(0),
        baudrate: AtomicU32::new(USB_SERIAL_DEFAULT_BAUDRATE),
        started: AtomicBool::new(false),
        session_closing: AtomicBool::new(false),
        rx_worker_started: AtomicBool::new(false),
        tx_worker_started: AtomicBool::new(false),
        rx_queue: RawSpinLock::new(VecDeque::new()),
        tx_queue: RawSpinLock::new(TxQueueState::new(queue_cap)),
        dropped_rx: AtomicUsize::new(0),
        input_source: Arc::new(PollSet::new()),
        output_source: Arc::new(PollSet::new()),
        output_lock: Mutex::new(()),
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
    let backend = new_usb_serial_backend(0, queue_cap, provider, spawner);
    (
        UsbSerialWriter {
            backend: backend.clone(),
        },
        backend,
    )
}

struct UsbTxWindow<'a> {
    queue: &'a mut VecDeque<u8>,
    room: usize,
    written: usize,
}

impl TxWindow for UsbTxWindow<'_> {
    fn room(&self) -> usize {
        self.room
    }

    fn append_exact(&mut self, bytes: &[u8]) {
        assert!(
            bytes.len() <= self.room,
            "UsbTxWindow::append_exact exceeded reserved room"
        );
        if bytes.is_empty() {
            return;
        }
        debug_assert!(self.queue.capacity() >= self.queue.len() + bytes.len());
        self.queue.extend(bytes.iter().copied());
        self.room -= bytes.len();
        self.written += bytes.len();
    }
}

/// Pauses new TX producer admissions in the `tx_queue` domain (never touching
/// `Tty::write_lock`) and notifies TX waiters on resume.
struct TxPauseGuard<'a> {
    backend: &'a UsbSerialBackendState,
}

impl<'a> TxPauseGuard<'a> {
    fn new(backend: &'a UsbSerialBackendState) -> Self {
        backend.tx_queue.lock_irqsave().pause_count += 1;
        Self { backend }
    }
}

impl Drop for TxPauseGuard<'_> {
    fn drop(&mut self) {
        let should_wake = {
            let mut st = self.backend.tx_queue.lock_irqsave();
            st.pause_count = st.pause_count.saturating_sub(1);
            st.free_room() > 0 && !self.backend.session_closing.load(Ordering::Acquire)
        };
        if should_wake {
            // SAFETY: `tx_queue` spinlock and `output_lock` have been released,
            // unpaused state is published, and neither `Tty::ldisc` nor any
            // lock re-entered by `Tty::poll()` or a TX waker is held
            // (`Terminal::termios_update` is only used to serialize `TCSETS*`).
            unsafe { self.backend.output_source.wake(IoEvents::OUT) };
        }
    }
}

enum PopTxOutcome {
    Chunk {
        session: Arc<UsbSerialSession>,
        len: usize,
    },
    Empty,
    Faulted(StarryError),
}

impl UsbSerialBackendState {
    fn ensure_started(self: &Arc<Self>) -> StarryResult<()> {
        self.ensure_session()?;
        self.started.store(true, Ordering::Release);
        self.start_rx_worker();
        Ok(())
    }

    fn check_not_faulted(&self) -> StarryResult<()> {
        let st = self.tx_queue.lock_irqsave();
        if st.faulted {
            return Err(st.fault_error());
        }
        if self.session_closing.load(Ordering::Acquire) {
            return Err(StarryError::Io);
        }
        Ok(())
    }

    // Attach lazily so the tty can exist before the adapter is plugged in. A
    // closing session rejects new opens until the RX worker finishes deferred
    // teardown.
    fn ensure_session(&self) -> StarryResult<Arc<UsbSerialSession>> {
        if self.session_closing.load(Ordering::Acquire) {
            return Err(StarryError::ResourceBusy);
        }

        let mut session = self.session.lock();
        if let Some(session) = session.as_ref() {
            return Ok(session.clone());
        }

        if self.session_closing.load(Ordering::Acquire) {
            return Err(StarryError::ResourceBusy);
        }

        let baudrate = self.baudrate.load(Ordering::Acquire);
        let ops = self.provider.attach(self.index, baudrate)?;
        let generation = self.next_session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let new_session = Arc::new(UsbSerialSession { generation, ops });
        *session = Some(new_session.clone());
        {
            let mut st = self.tx_queue.lock_irqsave();
            st.session_gen = generation;
            st.accepting = true;
            st.faulted = false;
            st.fault_err = None;
            st.queue.clear();
        }
        drop(session);
        // SAFETY: session and queue locks are released; new session is ready.
        unsafe { self.output_source.wake(IoEvents::OUT) };
        Ok(new_session)
    }

    fn set_baudrate(self: &Arc<Self>, baudrate: u32) -> StarryResult<()> {
        if baudrate == 0 {
            return Ok(());
        }
        let old = self.baudrate.swap(baudrate, Ordering::AcqRel);
        if old == baudrate {
            return Ok(());
        }
        let session = self.ensure_session()?;
        if let Err(err) = session.ops.set_baud(baudrate) {
            let fault = TxFault::from_starry(&err);
            self.fail_session_tx(&session, fault);
            self.baudrate.store(old, Ordering::Release);
            return Err(fault.into_starry());
        }
        Ok(())
    }

    fn with_tx<R>(self: &Arc<Self>, f: impl FnOnce(&mut dyn TxWindow) -> R) -> StarryResult<R> {
        let (result, enqueued) = {
            let mut st = self.tx_queue.lock_irqsave();
            if st.faulted {
                return Err(st.fault_error());
            }
            if self.session_closing.load(Ordering::Acquire) {
                return Err(StarryError::Io);
            }
            if !st.accepting {
                return Err(StarryError::NoSuchDevice);
            }
            let room = st.free_room().min(USB_SERIAL_TX_CHUNK);
            let mut window = UsbTxWindow {
                queue: &mut st.queue,
                room,
                written: 0,
            };
            let result = f(&mut window);
            (result, window.written > 0)
        };
        if enqueued {
            self.start_tx_worker();
        }
        Ok(result)
    }

    fn poll_write(&self) -> bool {
        if self.session_closing.load(Ordering::Acquire) {
            return false;
        }
        self.tx_queue.lock_irqsave().free_room() > 0
    }

    fn tx_faulted(&self) -> bool {
        self.session_closing.load(Ordering::Acquire) || self.tx_queue.lock_irqsave().faulted
    }

    fn pop_tx_chunk_for_active_session(
        &self,
        buf: &mut [u8; USB_SERIAL_TX_CHUNK],
    ) -> PopTxOutcome {
        let current_session = self.session.lock().clone();
        let mut st = self.tx_queue.lock_irqsave();
        if st.faulted {
            st.in_flight = false;
            return PopTxOutcome::Faulted(st.fault_error());
        }
        let Some(session) = current_session else {
            st.in_flight = false;
            return PopTxOutcome::Empty;
        };
        if st.session_gen != session.generation || !st.accepting {
            st.in_flight = false;
            return PopTxOutcome::Empty;
        }
        let len = st.queue.len().min(USB_SERIAL_TX_CHUNK);
        if len == 0 {
            st.in_flight = false;
            return PopTxOutcome::Empty;
        }
        for slot in buf.iter_mut().take(len) {
            *slot = st
                .queue
                .pop_front()
                .expect("usb serial tx queue length changed while locked");
        }
        st.in_flight = true;
        PopTxOutcome::Chunk { session, len }
    }

    fn is_session_current(&self, candidate: &Arc<UsbSerialSession>) -> bool {
        self.session
            .lock()
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, candidate))
    }

    fn clear_in_flight_if_generation(&self, generation: u64) {
        let mut st = self.tx_queue.lock_irqsave();
        if st.session_gen == generation {
            st.in_flight = false;
        }
    }

    /// Publishes a hardware TX fault ONLY if `failed_session` is still the
    /// active session, clearing only that session's queued tail and broadcasting
    /// to all waiters. A late failure from a superseded session cannot corrupt
    /// or clear a newer session's queue.
    fn fail_session_tx(&self, failed_session: &Arc<UsbSerialSession>, fault: TxFault) {
        let is_current = {
            let current = self.session.lock();
            let matches = current
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, failed_session));
            let mut st = self.tx_queue.lock_irqsave();
            if st.session_gen == failed_session.generation {
                st.in_flight = false;
                if matches {
                    st.accepting = false;
                    st.faulted = true;
                    st.fault_err = Some(fault);
                    st.queue.clear();
                }
            }
            matches
        };

        if is_current {
            self.request_session_teardown(Some(failed_session), fault);
            // SAFETY: fault state is published and all locks have been released
            // before broadcasting to blocked writers and poll observers.
            unsafe {
                self.output_source
                    .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
            }
        }
    }

    /// Drains all queued and in-flight chunks while holding `output_lock`.
    ///
    /// Queue space is published immediately after popping each chunk (before
    /// `bulk_out` blocks), and short transfers resume from the exact remaining
    /// `offset` without rolling back already-accepted user writes.
    fn drain_tx_queue_locked(self: &Arc<Self>) -> StarryResult<()> {
        let mut chunk = [0u8; USB_SERIAL_TX_CHUNK];
        loop {
            let (session, len) = match self.pop_tx_chunk_for_active_session(&mut chunk) {
                PopTxOutcome::Chunk { session, len } => (session, len),
                PopTxOutcome::Empty => return Ok(()),
                PopTxOutcome::Faulted(err) => return Err(err),
            };

            // Popping freed FIFO space; notify waiting writers immediately
            // before entering synchronous `bulk_out`.
            // SAFETY: `tx_queue` lock has been dropped; `output_lock` is never
            // acquired by `with_tx` or `Tty::poll`.
            unsafe { self.output_source.wake(IoEvents::OUT) };

            let mut offset = 0usize;
            while offset < len {
                if offset > 0 && !self.is_session_current(&session) {
                    return Ok(());
                }
                let actual = match session.ops.bulk_out(&chunk[offset..len]) {
                    Ok(actual) => actual,
                    Err(err) => {
                        let fault = TxFault::from_starry(&err);
                        self.fail_session_tx(&session, fault);
                        return Err(fault.into_starry());
                    }
                };

                if actual == 0 {
                    self.fail_session_tx(&session, TxFault::WriteZero);
                    return Err(StarryError::WriteZero);
                }

                if actual > len - offset {
                    self.fail_session_tx(&session, TxFault::Io);
                    return Err(StarryError::Io);
                }

                offset += actual;
            }
            self.clear_in_flight_if_generation(session.generation);
        }
    }

    fn drain_rx(&self, buf: &mut [u8]) -> usize {
        let mut queue = self.rx_queue.lock_irqsave();
        let count = buf.len().min(queue.len());
        for slot in buf.iter_mut().take(count) {
            *slot = queue
                .pop_front()
                .expect("usb serial rx queue length changed while locked");
        }
        count
    }

    fn push_rx(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut dropped = 0usize;
        {
            let mut queue = self.rx_queue.lock_irqsave();
            for &byte in bytes {
                if queue.len() < USB_SERIAL_RX_QUEUE_CAP {
                    queue.push_back(byte);
                } else {
                    dropped += 1;
                }
            }
        }
        if dropped > 0 {
            let previous = self.dropped_rx.fetch_add(dropped, Ordering::AcqRel);
            if previous == 0 {
                warn!("usb-serial: ttyUSB{} RX queue full", self.index);
            }
        }
        unsafe { self.input_source.wake(IoEvents::IN) };
    }

    fn request_session_teardown(
        &self,
        failed_session: Option<&Arc<UsbSerialSession>>,
        fault_err: TxFault,
    ) {
        let matched_gen = {
            let session = self.session.lock();
            match (session.as_ref(), failed_session) {
                (Some(current), Some(failed)) if Arc::ptr_eq(current, failed) => {
                    Some(current.generation)
                }
                (Some(current), None) => Some(current.generation),
                _ => None,
            }
        };

        if let Some(target_gen) = matched_gen {
            self.session_closing.store(true, Ordering::Release);
            self.started.store(false, Ordering::Release);
            {
                let mut st = self.tx_queue.lock_irqsave();
                if st.session_gen == target_gen {
                    st.accepting = false;
                    st.faulted = true;
                    st.fault_err.get_or_insert(fault_err);
                    st.queue.clear();
                }
            }
            unsafe {
                self.input_source.wake_all(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
                self.output_source
                    .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
            }
            // Do not cancel an in-flight RX transfer from here. The kmod xHCI
            // backend does not yet provide a Stop Endpoint based cancellation
            // path, so teardown is deferred until the RX worker observes a real
            // USB completion or device error and can release the session.
            if !self.rx_worker_started.load(Ordering::Acquire) {
                self.finish_session_teardown(failed_session, fault_err);
            }
        }
    }

    fn finish_session_teardown(
        &self,
        failed_session: Option<&Arc<UsbSerialSession>>,
        fault_err: TxFault,
    ) {
        let dropped = {
            let mut session = self.session.lock();
            let should_clear = match (session.as_ref(), failed_session) {
                (Some(current), Some(failed)) => Arc::ptr_eq(current, failed),
                (Some(_), None) => true,
                (None, _) => false,
            };
            should_clear.then(|| session.take()).flatten()
        };

        if let Some(dropped_session) = dropped {
            self.started.store(false, Ordering::Release);
            self.rx_queue.lock_irqsave().clear();
            {
                let mut st = self.tx_queue.lock_irqsave();
                if st.session_gen == dropped_session.generation {
                    st.accepting = false;
                    st.faulted = true;
                    st.fault_err.get_or_insert(fault_err);
                    st.queue.clear();
                }
            }
            self.rx_worker_started.store(false, Ordering::Release);
            self.session_closing.store(false, Ordering::Release);
            unsafe {
                self.input_source.wake_all(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
                self.output_source
                    .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
            }
        } else if failed_session.is_none() {
            self.rx_worker_started.store(false, Ordering::Release);
            self.session_closing.store(false, Ordering::Release);
        }
    }

    fn start_rx_worker(self: &Arc<Self>) {
        if self
            .rx_worker_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let backend = self.clone();
        let spawned = self.spawner.spawn_rx(Box::new(move || {
            let mut buf = [0u8; USB_SERIAL_RX_CHUNK];
            loop {
                if backend.session_closing.load(Ordering::Acquire) {
                    // RX worker is the only path that can safely complete
                    // teardown while a synchronous bulk IN may be in flight.
                    backend.finish_session_teardown(None, TxFault::Io);
                    break;
                }

                let session = match backend.ensure_session() {
                    Ok(session) => session,
                    Err(err) => {
                        if backend.session_closing.load(Ordering::Acquire) {
                            backend.finish_session_teardown(None, TxFault::from_starry(&err));
                        } else {
                            warn!(
                                "usb-serial: ttyUSB{} RX worker failed to attach: {err:?}",
                                backend.index
                            );
                            backend.rx_worker_started.store(false, Ordering::Release);
                        }
                        break;
                    }
                };
                match session.ops.bulk_in(&mut buf) {
                    Ok(0) => crate::task::yield_now(),
                    Ok(actual) => {
                        backend.push_rx(&buf[..actual.min(buf.len())]);
                        if backend.session_closing.load(Ordering::Acquire) {
                            backend.finish_session_teardown(Some(&session), TxFault::Io);
                            break;
                        }
                    }
                    Err(err) => {
                        let fault = TxFault::from_starry(&err);
                        backend.finish_session_teardown(Some(&session), fault);
                        warn!(
                            "usb-serial: ttyUSB{} RX worker stopped: {err:?}",
                            backend.index
                        );
                        break;
                    }
                }
            }
        }));
        if !spawned {
            self.rx_worker_started.store(false, Ordering::Release);
        }
    }

    fn start_tx_worker(self: &Arc<Self>) {
        if self
            .tx_worker_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let backend = self.clone();
        self.spawner.spawn_tx(Box::new(move || {
            loop {
                let result = {
                    let _guard = backend.output_lock.lock();
                    backend.drain_tx_queue_locked()
                };
                if let Err(err) = result {
                    warn!(
                        "usb-serial: ttyUSB{} TX worker stopped: {err:?}",
                        backend.index
                    );
                }

                backend.tx_worker_started.store(false, Ordering::SeqCst);
                // Avoid a lost wakeup on BOTH normal and error exits: if a
                // producer (or a newly attached session after an old session
                // failed) queued bytes before we cleared `tx_worker_started`,
                // reclaim the worker flag and keep draining.
                let has_work = {
                    let st = backend.tx_queue.lock_irqsave();
                    st.accepting && !st.faulted && !st.queue.is_empty()
                };
                if !has_work
                    || backend
                        .tx_worker_started
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::Acquire)
                        .is_err()
                {
                    break;
                }
            }
        }));
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn trigger_rx_disconnect_for_test(&self, err: VfsError) {
        let current = self.session.lock().clone();
        self.finish_session_teardown(current.as_ref(), TxFault::from_vfs(err));
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn inject_late_old_session_failure_for_test(
        &self,
        old_session_gen: u64,
        ops: Arc<dyn UsbSerialSessionOps>,
        err: StarryError,
    ) {
        let stale = Arc::new(UsbSerialSession {
            generation: old_session_gen,
            ops,
        });
        self.fail_session_tx(&stale, TxFault::from_starry(&err));
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn current_session_gen_for_test(&self) -> u64 {
        self.tx_queue.lock_irqsave().session_gen
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn tx_queue_len_for_test(&self) -> usize {
        self.tx_queue.lock_irqsave().queue.len()
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn has_in_flight_for_test(&self) -> bool {
        self.tx_queue.lock_irqsave().in_flight
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn pop_bytes_and_wake_for_test(&self, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut st = self.tx_queue.lock_irqsave();
            let count = st.queue.len().min(max);
            for _ in 0..count {
                if let Some(byte) = st.queue.pop_front() {
                    out.push(byte);
                }
            }
        }
        if !out.is_empty() {
            unsafe { self.output_source.wake(IoEvents::OUT) };
        }
        out
    }
}

impl TtyRead for UsbSerialReader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        if !self.backend.started.load(Ordering::Acquire) {
            return 0;
        }
        self.backend.drain_rx(buf)
    }

    fn discard_input(&mut self) -> StarryResult<()> {
        self.backend.rx_queue.lock_irqsave().clear();
        Ok(())
    }
}

impl TtyWrite for UsbSerialWriter {
    fn open(&self) -> StarryResult<()> {
        self.backend.ensure_started()
    }

    fn with_tx<R>(&self, f: impl FnOnce(&mut dyn TxWindow) -> R) -> StarryResult<R> {
        self.backend.with_tx(f)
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
        self.backend.check_not_faulted()?;
        self.backend.ensure_started()?;
        let _guard = self.backend.output_lock.lock();
        self.backend.drain_tx_queue_locked()
    }

    fn discard_output(&self) -> StarryResult<()> {
        // Pause new admissions and drop all still-queued bytes immediately
        // before waiting on `output_lock`, so queued tails are discarded even
        // while an earlier in-flight `bulk_out` chunk finishes on hardware.
        let pause = TxPauseGuard::new(&self.backend);
        self.backend.tx_queue.lock_irqsave().queue.clear();
        let output_guard = self.backend.output_lock.lock();
        self.backend.tx_queue.lock_irqsave().queue.clear();
        drop(output_guard);
        drop(pause);
        Ok(())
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
        self.backend.check_not_faulted()?;
        self.backend.ensure_started()?;
        let pause_guard = TxPauseGuard::new(&self.backend);
        let output_guard = self.backend.output_lock.lock();
        let result = (|| -> StarryResult<()> {
            if drain {
                self.backend.drain_tx_queue_locked()?;
            }
            self.termios_changed(old, new)?;
            publish();
            Ok(())
        })();
        drop(output_guard);
        drop(pause_guard);
        result
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
    use core::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };
    use std::{
        sync::{Condvar, Mutex as StdMutex},
        thread,
    };

    use ax_fs_ng::file::{StagedWritePolicy, write_staged};
    use ax_io::{IoBuf, Read};
    use axfs_ng_vfs::VfsError;
    use axpoll::{IoEvents, PollRegistrar, SharedObserver};

    use super::{
        USB_SERIAL_TX_CHUNK, UsbSerialPortProvider, UsbSerialSessionOps, UsbWorkerSpawner,
        new_test_usb_serial_writer,
    };
    use crate::{
        StarryError, StarryResult,
        pseudofs::dev::tty::terminal::{
            ldisc::{TtyWrite, write_tty_output},
            termios::Termios2,
        },
    };

    struct FlagWaker(AtomicBool);

    impl alloc::task::Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct SliceSrc<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl IoBuf for SliceSrc<'_> {
        fn remaining(&self) -> usize {
            self.bytes.len() - self.pos
        }
    }

    impl Read for SliceSrc<'_> {
        fn read(&mut self, buf: &mut [u8]) -> ax_io::Result<usize> {
            let n = buf.len().min(self.remaining());
            buf[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct StdThreadSpawner {
        tx_spawns: AtomicUsize,
    }

    impl StdThreadSpawner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                tx_spawns: AtomicUsize::new(0),
            })
        }
    }

    impl UsbWorkerSpawner for StdThreadSpawner {
        fn spawn_rx(&self, _task: Box<dyn FnOnce() + Send + 'static>) -> bool {
            false
        }

        fn spawn_tx(&self, task: Box<dyn FnOnce() + Send + 'static>) {
            self.tx_spawns.fetch_add(1, Ordering::AcqRel);
            thread::spawn(task);
        }
    }

    enum BulkOutAction {
        CompleteAll,
        Short(usize),
        Zero,
        Error(VfsError),
    }

    struct BlockingUsbState {
        blocked: bool,
        in_bulk_out: usize,
        bulk_out_calls: usize,
        actions: VecDeque<BulkOutAction>,
        sent: Vec<u8>,
        baud_updates: Vec<u32>,
    }

    struct FakeBlockingSession {
        state: StdMutex<BlockingUsbState>,
        cv: Condvar,
    }

    impl FakeBlockingSession {
        fn new(blocked: bool, actions: impl IntoIterator<Item = BulkOutAction>) -> Arc<Self> {
            Arc::new(Self {
                state: StdMutex::new(BlockingUsbState {
                    blocked,
                    in_bulk_out: 0,
                    bulk_out_calls: 0,
                    actions: actions.into_iter().collect(),
                    sent: Vec::new(),
                    baud_updates: Vec::new(),
                }),
                cv: Condvar::new(),
            })
        }

        fn wait_until_entered_bulk_out(&self, expected_calls: usize) {
            let mut st = self.state.lock().unwrap();
            let (guard, timeout) = self
                .cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| {
                    s.bulk_out_calls < expected_calls
                })
                .unwrap();
            st = guard;
            assert!(
                !timeout.timed_out(),
                "timed out waiting for bulk_out call #{expected_calls} (saw {})",
                st.bulk_out_calls
            );
        }

        fn wait_until_sent_len(&self, target: usize) {
            let mut st = self.state.lock().unwrap();
            let (guard, timeout) = self
                .cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| s.sent.len() < target)
                .unwrap();
            st = guard;
            assert!(
                !timeout.timed_out(),
                "timed out waiting for {target} sent bytes (got {})",
                st.sent.len()
            );
        }

        fn set_blocked(&self, blocked: bool) {
            let mut st = self.state.lock().unwrap();
            st.blocked = blocked;
            self.cv.notify_all();
        }

        fn sent(&self) -> Vec<u8> {
            self.state.lock().unwrap().sent.clone()
        }

        fn baud_updates(&self) -> Vec<u32> {
            self.state.lock().unwrap().baud_updates.clone()
        }
    }

    impl UsbSerialSessionOps for FakeBlockingSession {
        fn bulk_in(&self, _buf: &mut [u8]) -> StarryResult<usize> {
            Err(StarryError::Io)
        }

        fn bulk_out(&self, buf: &[u8]) -> StarryResult<usize> {
            let mut st = self.state.lock().unwrap();
            st.bulk_out_calls += 1;
            st.in_bulk_out += 1;
            self.cv.notify_all();
            while st.blocked {
                st = self.cv.wait(st).unwrap();
            }
            st.in_bulk_out -= 1;
            let action = st.actions.pop_front().unwrap_or(BulkOutAction::CompleteAll);
            let result = match action {
                BulkOutAction::CompleteAll => {
                    st.sent.extend_from_slice(buf);
                    Ok(buf.len())
                }
                BulkOutAction::Short(limit) => {
                    let take = buf.len().min(limit);
                    st.sent.extend_from_slice(&buf[..take]);
                    Ok(take)
                }
                BulkOutAction::Zero => Ok(0),
                BulkOutAction::Error(err) => Err(StarryError::from(err)),
            };
            self.cv.notify_all();
            result
        }

        fn set_baud(&self, baudrate: u32) -> StarryResult<()> {
            self.state.lock().unwrap().baud_updates.push(baudrate);
            Ok(())
        }
    }

    struct SequenceProvider {
        sessions: StdMutex<VecDeque<Arc<FakeBlockingSession>>>,
    }

    impl SequenceProvider {
        fn new(sessions: impl IntoIterator<Item = Arc<FakeBlockingSession>>) -> Arc<Self> {
            Arc::new(Self {
                sessions: StdMutex::new(sessions.into_iter().collect()),
            })
        }
    }

    impl UsbSerialPortProvider for SequenceProvider {
        fn attach(
            &self,
            _index: usize,
            _baudrate: u32,
        ) -> StarryResult<Arc<dyn UsbSerialSessionOps>> {
            self.sessions
                .lock()
                .unwrap()
                .pop_front()
                .map(|s| s as Arc<dyn UsbSerialSessionOps>)
                .ok_or(StarryError::NoSuchDevice)
        }
    }

    fn wait_until(pred: impl Fn() -> bool, msg: &str) {
        let start = std::time::Instant::now();
        while !pred() {
            assert!(start.elapsed() < Duration::from_secs(3), "timeout: {msg}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn usb_nonblocking_submit_never_waits_on_bulk_out_and_full_fifo_returns_wouldblock() {
        let session = FakeBlockingSession::new(true, []);
        let provider = SequenceProvider::new([session.clone()]);
        let spawner = StdThreadSpawner::new();
        let (writer, backend) = new_test_usb_serial_writer(512, provider, spawner);
        writer.open().unwrap();

        // First 256 B triggers TX worker which pops it and blocks inside bulk_out.
        let chunk0 = alloc::vec![b'0'; 256];
        assert_eq!(write_tty_output(&writer, None, &chunk0).unwrap(), 256);
        session.wait_until_entered_bulk_out(1);
        assert!(backend.has_in_flight_for_test());

        // While bulk_out is STILL blocked, user submits 512 B (fills FIFO) without
        // blocking on hardware, and the next byte immediately fails with WouldBlock.
        let chunk1 = alloc::vec![b'1'; 256];
        let chunk2 = alloc::vec![b'2'; 256];
        assert_eq!(write_tty_output(&writer, None, &chunk1).unwrap(), 256);
        assert_eq!(write_tty_output(&writer, None, &chunk2).unwrap(), 256);
        assert!(!writer.poll_write());
        assert!(matches!(
            write_tty_output(&writer, None, b"overflow"),
            Err(StarryError::WouldBlock)
        ));

        // Release hardware: all 768 bytes arrive in exact FIFO order without duplication.
        session.set_blocked(false);
        session.wait_until_sent_len(768);
        writer.drain().unwrap();
        let sent = session.sent();
        assert_eq!(sent.len(), 768);
        assert_eq!(&sent[0..256], &chunk0[..]);
        assert_eq!(&sent[256..512], &chunk1[..]);
        assert_eq!(&sent[512..768], &chunk2[..]);
    }

    #[test]
    fn usb_short_transfer_resumes_offset_without_duplication() {
        let session = FakeBlockingSession::new(
            false,
            [
                BulkOutAction::Short(64),
                BulkOutAction::Short(100),
                BulkOutAction::CompleteAll,
            ],
        );
        let provider = SequenceProvider::new([session.clone()]);
        let (writer, _backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
        writer.open().unwrap();

        let payload: Vec<u8> = (0u8..=255).collect();
        assert_eq!(write_tty_output(&writer, None, &payload).unwrap(), 256);
        writer.drain().unwrap();
        assert_eq!(session.sent(), payload);
        assert_eq!(session.state.lock().unwrap().bulk_out_calls, 3);
    }

    #[test]
    fn usb_fail_after_two_256b_chunks_preserves_accepted_count_and_wakes_all_waiters() {
        let session = FakeBlockingSession::new(
            true,
            [
                BulkOutAction::CompleteAll,
                BulkOutAction::CompleteAll,
                BulkOutAction::Error(VfsError::Io),
            ],
        );
        let provider = SequenceProvider::new([session.clone()]);
        let (writer, _backend) =
            new_test_usb_serial_writer(2048, provider, StdThreadSpawner::new());
        writer.open().unwrap();

        // Register two TX observers before releasing the failing 3rd transfer.
        let tx_source = writer.tx_poll_source().unwrap();
        let obs1 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let obs2 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let w1 = core::task::Waker::from(obs1.clone());
        let w2 = core::task::Waker::from(obs2.clone());
        let mut r1 = PollRegistrar::<SharedObserver>::new(&w1);
        let mut r2 = PollRegistrar::<SharedObserver>::new(&w2);
        unsafe {
            r1.register(tx_source.as_ref(), IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
            r2.register(tx_source.as_ref(), IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
        }

        // Submit 1024 B through the unified staged loop: FIFO acceptance is
        // the commit point, so user sees 1024 B committed without rollback.
        let payload: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        let mut src = SliceSrc {
            bytes: &payload,
            pos: 0,
        };
        let mut scratch = alloc::vec![0u8; 512];
        let accepted = write_staged(
            &mut src,
            &mut scratch,
            StagedWritePolicy::StreamProgressFirst { nonblocking: false },
            |slice| write_tty_output(&writer, None, slice),
        )
        .unwrap();
        assert_eq!(accepted, 1024);

        // Unblock hardware: first two 256 B chunks succeed, third fails with Io.
        session.set_blocked(false);
        wait_until(|| writer.tx_faulted(), "fault must be published");

        assert_eq!(session.sent(), &payload[..512]);
        assert!(!writer.poll_write());
        assert!(obs1.0.load(Ordering::Acquire));
        assert!(obs2.0.load(Ordering::Acquire));
        assert!(matches!(write_tty_output(&writer, None, b""), Err(StarryError::Io)));
        assert!(matches!(
            write_tty_output(&writer, None, b"more"),
            Err(StarryError::Io)
        ));
        assert!(matches!(writer.drain(), Err(StarryError::Io)));
    }

    #[test]
    fn usb_zero_transfer_triggers_fault_and_wakes_all_waiters() {
        let session = FakeBlockingSession::new(false, [BulkOutAction::Zero]);
        let provider = SequenceProvider::new([session]);
        let (writer, _backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
        writer.open().unwrap();

        let tx_source = writer.tx_poll_source().unwrap();
        let obs = Arc::new(FlagWaker(AtomicBool::new(false)));
        let w = core::task::Waker::from(obs.clone());
        let mut reg = PollRegistrar::<SharedObserver>::new(&w);
        unsafe { reg.register(tx_source.as_ref(), IoEvents::OUT | IoEvents::ERR | IoEvents::HUP) };

        assert_eq!(write_tty_output(&writer, None, b"hello").unwrap(), 5);
        wait_until(|| writer.tx_faulted(), "zero transfer must publish fault");
        assert!(obs.0.load(Ordering::Acquire));
        assert!(writer.drain().is_err());
        assert!(write_tty_output(&writer, None, b"x").is_err());
    }

    #[test]
    fn usb_disconnect_and_reconnect_does_not_replay_committed_prefix() {
        let session1 = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
        let session2 = FakeBlockingSession::new(false, []);
        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let (writer, _backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
        writer.open().unwrap();

        assert_eq!(write_tty_output(&writer, None, b"OLD_PREFIX").unwrap(), 10);
        session1.wait_until_entered_bulk_out(1);
        assert_eq!(write_tty_output(&writer, None, b"OLD_TAIL").unwrap(), 8);

        // Fail session 1 and wait for fault + teardown.
        session1.set_blocked(false);
        wait_until(|| writer.tx_faulted(), "session1 must fault");
        assert!(session1.sent().is_empty());

        // Reopen attaches session 2: neither OLD_PREFIX nor OLD_TAIL may replay.
        writer.open().unwrap();
        assert!(!writer.tx_faulted());
        assert!(writer.poll_write());
        assert_eq!(write_tty_output(&writer, None, b"FRESH_S2").unwrap(), 8);
        writer.drain().unwrap();
        assert_eq!(session2.sent(), b"FRESH_S2");
    }

    #[test]
    fn usb_late_old_session_error_does_not_corrupt_or_clear_new_session() {
        let session1 = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
        let session2 = FakeBlockingSession::new(false, []);
        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let (writer, backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
        writer.open().unwrap();
        let gen1 = backend.current_session_gen_for_test();

        // Session 1 enters blocking bulk_out.
        assert_eq!(write_tty_output(&writer, None, b"STALE_1").unwrap(), 7);
        session1.wait_until_entered_bulk_out(1);

        // RX disconnects session 1 while session 1's bulk_out is still blocked,
        // then session 2 attaches and accepts new data.
        backend.trigger_rx_disconnect_for_test(VfsError::Io);
        writer.open().unwrap();
        assert_ne!(backend.current_session_gen_for_test(), gen1);
        assert_eq!(write_tty_output(&writer, None, b"SESSION2_OK").unwrap(), 11);

        // Also inject a direct late stale-session failure to verify generation isolation.
        backend.inject_late_old_session_failure_for_test(
            gen1,
            session1.clone(),
            StarryError::Io,
        );
        assert!(!writer.tx_faulted());

        // Unblock session 1's late failing bulk_out: worker must NOT clear
        // session 2's queue and must recheck & drain session 2 on error exit!
        session1.set_blocked(false);
        session2.wait_until_sent_len(11);
        writer.drain().unwrap();
        assert!(!writer.tx_faulted());
        assert_eq!(session2.sent(), b"SESSION2_OK");
    }

    #[test]
    fn usb_concurrent_enqueue_during_worker_exit_never_strands_bytes() {
        let session = FakeBlockingSession::new(false, []);
        let provider = SequenceProvider::new([session.clone()]);
        let (writer, backend) =
            new_test_usb_serial_writer(4096, provider, StdThreadSpawner::new());
        writer.open().unwrap();

        let mut expected = Vec::new();
        for round in 0..200u16 {
            let chunk = [(round & 0xff) as u8, ((round >> 8) & 0xff) as u8, b'X'];
            expected.extend_from_slice(&chunk);
            assert_eq!(write_tty_output(&writer, None, &chunk).unwrap(), chunk.len());
            if round % 7 == 0 {
                // Give the TX worker a chance to race its exit handoff.
                thread::yield_now();
            }
        }
        session.wait_until_sent_len(expected.len());
        writer.drain().unwrap();
        assert_eq!(backend.tx_queue_len_for_test(), 0);
        assert_eq!(session.sent(), expected);
    }

    #[test]
    fn usb_drain_waits_for_in_flight_chunk_on_success_and_error() {
        // Case A: in-flight succeeds -> drain blocks until bulk_out finishes, then Ok(()).
        let session_ok = FakeBlockingSession::new(true, []);
        let (writer_ok, backend_ok) = new_test_usb_serial_writer(
            512,
            SequenceProvider::new([session_ok.clone()]),
            StdThreadSpawner::new(),
        );
        writer_ok.open().unwrap();
        assert_eq!(write_tty_output(&writer_ok, None, b"INFLIGHT").unwrap(), 8);
        session_ok.wait_until_entered_bulk_out(1);
        assert_eq!(backend_ok.tx_queue_len_for_test(), 0);
        assert!(backend_ok.has_in_flight_for_test());

        let drain_done = Arc::new(AtomicBool::new(false));
        let drain_done_bg = drain_done.clone();
        let writer_bg = writer_ok.clone();
        let handle = thread::spawn(move || {
            let res = writer_bg.drain();
            drain_done_bg.store(true, Ordering::Release);
            res
        });

        // Give drain thread time to enter; it MUST NOT complete while bulk_out is blocked.
        thread::sleep(Duration::from_millis(40));
        assert!(
            !drain_done.load(Ordering::Acquire),
            "drain() must wait for in-flight bulk_out even when tx_queue is empty"
        );
        session_ok.set_blocked(false);
        handle.join().unwrap().unwrap();
        assert_eq!(session_ok.sent(), b"INFLIGHT");

        // Case B: in-flight fails -> drain exits cleanly with Err(Io).
        let session_err = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
        let (writer_err, _backend_err) = new_test_usb_serial_writer(
            512,
            SequenceProvider::new([session_err.clone()]),
            StdThreadSpawner::new(),
        );
        writer_err.open().unwrap();
        assert_eq!(write_tty_output(&writer_err, None, b"FAILME").unwrap(), 6);
        session_err.wait_until_entered_bulk_out(1);
        let w_err_bg = writer_err.clone();
        let err_handle = thread::spawn(move || w_err_bg.drain());
        thread::sleep(Duration::from_millis(20));
        session_err.set_blocked(false);
        assert!(matches!(err_handle.join().unwrap(), Err(StarryError::Io)));
    }

    #[test]
    fn usb_flush_and_reconfigure_serialize_with_in_flight_and_pause_queue() {
        // 1. discard_output keeps in-flight chunk, discards queued tail, and resumes admissions.
        let session = FakeBlockingSession::new(true, []);
        let (writer, backend) = new_test_usb_serial_writer(
            1024,
            SequenceProvider::new([session.clone()]),
            StdThreadSpawner::new(),
        );
        writer.open().unwrap();

        let inflight = alloc::vec![b'I'; USB_SERIAL_TX_CHUNK];
        let queued_tail = alloc::vec![b'Q'; 128];
        assert_eq!(
            write_tty_output(&writer, None, &inflight).unwrap(),
            USB_SERIAL_TX_CHUNK
        );
        session.wait_until_entered_bulk_out(1);
        assert_eq!(write_tty_output(&writer, None, &queued_tail).unwrap(), 128);

        let w_flush = writer.clone();
        let flush_thread = thread::spawn(move || w_flush.discard_output());
        wait_until(|| !writer.poll_write(), "flush must pause new submissions");
        assert!(matches!(
            write_tty_output(&writer, None, b"PAUSED"),
            Err(StarryError::WouldBlock)
        ));
        // Unblock in-flight chunk; queued tail was discarded while in-flight
        // completed cleanly without retraction or duplication.
        session.set_blocked(false);
        flush_thread.join().unwrap().unwrap();
        assert_eq!(backend.tx_queue_len_for_test(), 0);
        assert_eq!(session.sent(), inflight);

        // 2. update_termios(drain = true) pauses new producers via TxPauseGuard
        //    (without touching Tty::write_lock), drains queued bytes BEFORE
        //    set_baud and BEFORE publish, then resumes and wakes TX observers.
        session.set_blocked(true);
        assert_eq!(write_tty_output(&writer, None, b"BEFORE_BAUD").unwrap(), 11);
        session.wait_until_entered_bulk_out(2);

        let old = Termios2::default_b115200();
        let new = Termios2::default_with_baudrate(230_400);
        let published = Arc::new(AtomicBool::new(false));
        let published_bg = published.clone();
        let w_reconf = writer.clone();
        let reconf_thread = thread::spawn(move || {
            w_reconf.update_termios(&old, &new, true, &mut || {
                published_bg.store(true, Ordering::Release);
            })
        });

        wait_until(
            || !writer.poll_write(),
            "update_termios must pause new submissions",
        );
        assert!(matches!(
            write_tty_output(&writer, None, b"BLOCKED_BY_RECONF"),
            Err(StarryError::WouldBlock)
        ));
        let tx_source = writer.tx_poll_source().unwrap();
        let resume_obs = Arc::new(FlagWaker(AtomicBool::new(false)));
        let resume_w = core::task::Waker::from(resume_obs.clone());
        let mut resume_reg = PollRegistrar::<SharedObserver>::new(&resume_w);
        unsafe { resume_reg.register(tx_source.as_ref(), IoEvents::OUT) };

        session.set_blocked(false);
        reconf_thread.join().unwrap().unwrap();
        assert!(published.load(Ordering::Acquire));
        assert!(resume_obs.0.load(Ordering::Acquire));
        assert_eq!(session.baud_updates(), alloc::vec![230_400]);
        assert!(session.sent().ends_with(b"BEFORE_BAUD"));
        assert!(writer.poll_write());
        assert_eq!(write_tty_output(&writer, None, b"AFTER_BAUD").unwrap(), 10);
        writer.drain().unwrap();
        assert!(session.sent().ends_with(b"AFTER_BAUD"));
    }
}
