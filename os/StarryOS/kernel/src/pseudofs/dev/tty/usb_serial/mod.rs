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

struct UsbSerialSession {
    generation: u64,
    ops: Arc<dyn UsbSerialSessionOps>,
}

/// Lifecycle state of the attached USB hardware session, protected by
/// `UsbSerialBackendState::session`.
///
/// Holding `Closing` across lock-external session drop prevents `ensure_session`
/// from installing the next generation before the previous generation's RX
/// queue, RX worker ownership, and fault state have finished committing.
enum SessionSlot {
    Detached,
    Active(Arc<UsbSerialSession>),
    Closing {
        generation: u64,
        session: Option<Arc<UsbSerialSession>>,
        fault: TxFault,
    },
}

struct SessionState {
    slot: SessionSlot,
    /// Generation owning the single active RX worker thread, if any.
    rx_worker_gen: Option<u64>,
}

impl SessionState {
    fn new() -> Self {
        Self {
            slot: SessionSlot::Detached,
            rx_worker_gen: None,
        }
    }
}

#[cfg(all(test, not(axtest)))]
type SessionHook = Box<dyn Fn(u64) + Send + Sync>;

/// Producer-domain TX queue and session-scoped status protected by `tx_queue`.
///
/// # Lock ordering
/// 1. `Tty::write_lock` (user writes only; never acquired by TX worker, echo,
///    flush, drain, termios update, or teardown)
/// 2. `Terminal::termios_update` (never acquired by `Tty::poll` or TX wakers;
///    `Tty::ldisc` is dropped before `discard_output`)
/// 3. `UsbSerialBackendState::output_lock` (serializes `bulk_out`, `drain`,
///    `discard_output`, and `update_termios`; never acquired by `with_tx`,
///    `try_write`, or RX teardown)
/// 4. `UsbSerialBackendState::session` (session lifecycle, generation checks,
///    and RX worker ownership; never held across hardware drop or `wake_all`)
/// 5. `UsbSerialBackendState::rx_queue` / `UsbSerialBackendState::tx_queue`
///    (innermost leaf spinlocks; never nested with each other, and never held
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
    // Owns the usbfs lease, claimed interface, and generation lifecycle
    // transitions (`Detached` / `Active(G)` / `Closing(G)` + `rx_worker_gen`).
    session: Mutex<SessionState>,
    next_session_gen: AtomicU64,
    baudrate: AtomicU32,
    started: AtomicBool,
    tx_worker_started: AtomicBool,
    rx_queue: RawSpinLock<VecDeque<u8>>,
    tx_queue: RawSpinLock<TxQueueState>,
    dropped_rx: AtomicUsize,
    input_source: Arc<PollSet>,
    output_source: Arc<PollSet>,
    output_lock: Mutex<()>,
    #[cfg(all(test, not(axtest)))]
    on_before_fail_tx: std::sync::Mutex<Option<SessionHook>>,
    #[cfg(all(test, not(axtest)))]
    on_after_take_closing: std::sync::Mutex<Option<SessionHook>>,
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
        rx_queue: RawSpinLock::new(VecDeque::new()),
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
            st.free_room() > 0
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
        let session = self.ensure_session()?;
        let rx_to_spawn = {
            let mut state = self.session.lock();
            match &state.slot {
                SessionSlot::Active(cur) if Arc::ptr_eq(cur, &session) => {
                    self.started.store(true, Ordering::Release);
                    if state.rx_worker_gen.is_none() {
                        state.rx_worker_gen = Some(session.generation);
                        Some(Arc::clone(&session))
                    } else {
                        None
                    }
                }
                SessionSlot::Closing { .. } => return Err(StarryError::ResourceBusy),
                _ => return Err(StarryError::Io),
            }
        };
        if let Some(rx_session) = rx_to_spawn {
            self.spawn_rx_worker(rx_session);
        }
        Ok(())
    }

    fn check_not_faulted(&self) -> StarryResult<()> {
        let st = self.tx_queue.lock_irqsave();
        if st.faulted {
            return Err(st.fault_error());
        }
        Ok(())
    }

    // Attach lazily so the tty can exist before the adapter is plugged in. A
    // closing session rejects new opens with ResourceBusy until teardown
    // finishes committing RX queue, RX worker ownership, and fault state.
    fn ensure_session(&self) -> StarryResult<Arc<UsbSerialSession>> {
        let mut state = self.session.lock();
        match &state.slot {
            SessionSlot::Active(session) => return Ok(Arc::clone(session)),
            SessionSlot::Closing { .. } => return Err(StarryError::ResourceBusy),
            SessionSlot::Detached => {}
        }

        let baudrate = self.baudrate.load(Ordering::Acquire);
        let ops = self.provider.attach(self.index, baudrate)?;
        let generation = self.next_session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let new_session = Arc::new(UsbSerialSession { generation, ops });
        state.slot = SessionSlot::Active(Arc::clone(&new_session));
        {
            let mut st = self.tx_queue.lock_irqsave();
            st.session_gen = generation;
            st.accepting = true;
            st.faulted = false;
            st.fault_err = None;
            st.in_flight = false;
            st.queue.clear();
        }
        drop(state);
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

    fn capture_write_session(&self) -> TxWriteSession {
        TxWriteSession::pinned(self.tx_queue.lock_irqsave().session_gen)
    }

    fn with_tx_in_session<R>(
        self: &Arc<Self>,
        session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> StarryResult<R> {
        let (result, enqueued) = {
            let mut st = self.tx_queue.lock_irqsave();
            if let Some(expected_gen) = session.generation()
                && st.session_gen != expected_gen
            {
                return Err(StarryError::Io);
            }
            if st.faulted {
                return Err(st.fault_error());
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
        self.tx_queue.lock_irqsave().free_room() > 0
    }

    fn tx_faulted(&self) -> bool {
        self.tx_queue.lock_irqsave().faulted
    }

    fn pop_tx_chunk_for_active_session(
        &self,
        buf: &mut [u8; USB_SERIAL_TX_CHUNK],
    ) -> PopTxOutcome {
        let state = self.session.lock();
        let current_session = match &state.slot {
            SessionSlot::Active(s) => Some(Arc::clone(s)),
            SessionSlot::Detached | SessionSlot::Closing { .. } => None,
        };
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

    fn is_session_active(&self, candidate: &Arc<UsbSerialSession>) -> bool {
        matches!(
            &self.session.lock().slot,
            SessionSlot::Active(cur) if Arc::ptr_eq(cur, candidate)
        )
    }

    fn clear_in_flight_if_generation(&self, generation: u64) {
        let mut st = self.tx_queue.lock_irqsave();
        if st.session_gen == generation {
            st.in_flight = false;
        }
    }

    fn fault_tx_queue_for_gen(&self, target_gen: u64, fault: TxFault, clear_in_flight: bool) {
        let mut st = self.tx_queue.lock_irqsave();
        if st.session_gen == target_gen {
            if clear_in_flight {
                st.in_flight = false;
            }
            st.accepting = false;
            st.faulted = true;
            st.fault_err.get_or_insert(fault);
            st.queue.clear();
        }
    }

    fn finalize_closing_slot(&self, target_gen: u64, clear_rx_worker: bool) -> bool {
        let finalized = {
            let mut state = self.session.lock();
            if clear_rx_worker && state.rx_worker_gen == Some(target_gen) {
                state.rx_worker_gen = None;
            }
            if matches!(
                state.slot,
                SessionSlot::Closing { generation, .. } if generation == target_gen
            ) {
                self.rx_queue.lock_irqsave().clear();
                state.slot = SessionSlot::Detached;
                true
            } else {
                false
            }
        };
        if finalized {
            // SAFETY: `session`, `rx_queue`, and `tx_queue` locks are released
            // and `Detached` + fault state has been committed.
            unsafe {
                self.input_source
                    .wake_all(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
                self.output_source
                    .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
            }
        }
        finalized
    }

    /// Unified session fault/teardown entry for TX and control paths.
    ///
    /// Performs generation identity verification, `started = false`,
    /// `SessionSlot::Closing(gen)` publication, and that generation's TX queue
    /// fault/close atomically under the `session -> tx_queue` lock order.
    /// Stale failures from superseded generations exit immediately without
    /// modifying global state or waking observers of a newer generation.
    fn fail_session_tx(&self, failed_session: &Arc<UsbSerialSession>, fault: TxFault) {
        #[cfg(all(test, not(axtest)))]
        self.invoke_before_fail_tx_hook(failed_session.generation);
        self.begin_session_teardown(failed_session, fault, true);
    }

    fn begin_session_teardown(
        &self,
        target: &Arc<UsbSerialSession>,
        fault: TxFault,
        clear_in_flight: bool,
    ) {
        let target_gen = target.generation;
        enum TeardownAction {
            Stale,
            DeferredToRx,
            FinishNow(Option<Arc<UsbSerialSession>>),
        }

        let action = {
            let mut state = self.session.lock();
            match &state.slot {
                SessionSlot::Active(cur) if Arc::ptr_eq(cur, target) => {
                    self.started.store(false, Ordering::Release);
                    self.fault_tx_queue_for_gen(target_gen, fault, clear_in_flight);
                    if state.rx_worker_gen == Some(target_gen) {
                        // Do not cancel an in-flight synchronous bulk IN from
                        // here; keep `Closing(target_gen)` until that
                        // generation's RX worker observes completion or error
                        // and finishes teardown.
                        state.slot = SessionSlot::Closing {
                            generation: target_gen,
                            session: Some(Arc::clone(target)),
                            fault,
                        };
                        TeardownAction::DeferredToRx
                    } else {
                        self.rx_queue.lock_irqsave().clear();
                        let old = match core::mem::replace(
                            &mut state.slot,
                            SessionSlot::Closing {
                                generation: target_gen,
                                session: None,
                                fault,
                            },
                        ) {
                            SessionSlot::Active(s) => Some(s),
                            _ => None,
                        };
                        TeardownAction::FinishNow(old)
                    }
                }
                _ => {
                    if clear_in_flight {
                        self.clear_in_flight_if_generation(target_gen);
                    }
                    TeardownAction::Stale
                }
            }
        };

        match action {
            TeardownAction::Stale => {}
            TeardownAction::DeferredToRx => {
                // SAFETY: `session` and `tx_queue` locks have been released and
                // fault/closing state is published before broadcasting.
                unsafe {
                    self.input_source
                        .wake_all(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
                    self.output_source
                        .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
                }
            }
            TeardownAction::FinishNow(dropped_session) => {
                // Drop hardware session reference outside all locks while
                // `Closing(target_gen)` holds off concurrent re-attach.
                drop(dropped_session);
                self.finalize_closing_slot(target_gen, false);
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
                if offset > 0 && !self.is_session_active(&session) {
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

    /// Enqueues RX bytes ONLY if `session` is still the active generation,
    /// returning `false` once teardown (`Closing` / `Detached`) has begun so
    /// stale RX bytes cannot leak across a generation boundary.
    fn push_rx_for_session(&self, session: &Arc<UsbSerialSession>, bytes: &[u8]) -> bool {
        let mut dropped = 0usize;
        {
            let state = self.session.lock();
            if !matches!(&state.slot, SessionSlot::Active(cur) if Arc::ptr_eq(cur, session)) {
                return false;
            }
            if !bytes.is_empty() {
                let mut queue = self.rx_queue.lock_irqsave();
                for &byte in bytes {
                    if queue.len() < USB_SERIAL_RX_QUEUE_CAP {
                        queue.push_back(byte);
                    } else {
                        dropped += 1;
                    }
                }
            }
        }
        if dropped > 0 {
            let previous = self.dropped_rx.fetch_add(dropped, Ordering::AcqRel);
            if previous == 0 {
                warn!("usb-serial: ttyUSB{} RX queue full", self.index);
            }
        }
        if !bytes.is_empty() {
            // SAFETY: `session` and `rx_queue` locks have been released and
            // RX bytes are published before waking readers.
            unsafe { self.input_source.wake(IoEvents::IN) };
        }
        true
    }

    /// Completes teardown for a specific `target` session generation.
    ///
    /// Keeps `SessionSlot::Closing(target_gen)` locked in place while dropping
    /// the old hardware session reference outside locks, then verifies the
    /// generation again before clearing `rx_worker_gen` and transitioning to
    /// `Detached`. This guarantees `ensure_session` cannot install the next
    /// generation until old RX queue, worker ownership, and fault state are
    /// completely committed. Never touches `output_lock`.
    fn finish_session_teardown(
        &self,
        target: Arc<UsbSerialSession>,
        fault_err: TxFault,
        from_rx_worker: bool,
    ) {
        let target_gen = target.generation;
        let (matched, claimed_drop) = {
            let mut state = self.session.lock();
            let matches_gen = match &state.slot {
                SessionSlot::Active(cur) => Arc::ptr_eq(cur, &target),
                SessionSlot::Closing { generation, .. } => *generation == target_gen,
                SessionSlot::Detached => false,
            };
            if !matches_gen {
                if from_rx_worker && state.rx_worker_gen == Some(target_gen) {
                    state.rx_worker_gen = None;
                }
                (false, None)
            } else {
                self.started.store(false, Ordering::Release);
                self.rx_queue.lock_irqsave().clear();
                self.fault_tx_queue_for_gen(target_gen, fault_err, false);
                let prev = core::mem::replace(
                    &mut state.slot,
                    SessionSlot::Closing {
                        generation: target_gen,
                        session: None,
                        fault: fault_err,
                    },
                );
                let taken = match prev {
                    SessionSlot::Active(s) => Some(s),
                    SessionSlot::Closing {
                        session,
                        fault: prev_fault,
                        ..
                    } => {
                        if let SessionSlot::Closing { fault, .. } = &mut state.slot {
                            *fault = prev_fault;
                        }
                        session
                    }
                    SessionSlot::Detached => None,
                };
                (true, taken)
            }
        };

        // Drop both the slot's reference and the caller's owned handle outside
        // locks so any hardware release runs lock-free while `Closing(gen)`
        // still blocks concurrent re-attach.
        drop(claimed_drop);
        drop(target);

        if !matched {
            return;
        }

        #[cfg(all(test, not(axtest)))]
        self.invoke_after_take_closing_hook(target_gen);

        self.finalize_closing_slot(target_gen, from_rx_worker);
    }

    fn spawn_rx_worker(self: &Arc<Self>, session: Arc<UsbSerialSession>) {
        let target_gen = session.generation;
        let backend = self.clone();
        let worker_session = Arc::clone(&session);
        let spawned = self.spawner.spawn_rx(Box::new(move || {
            backend.run_rx_worker(worker_session);
        }));
        if !spawned {
            let pending_fault = {
                let mut state = self.session.lock();
                if state.rx_worker_gen == Some(target_gen) {
                    state.rx_worker_gen = None;
                }
                match state.slot {
                    SessionSlot::Closing {
                        generation, fault, ..
                    } if generation == target_gen => Some(fault),
                    _ => None,
                }
            };
            if let Some(fault) = pending_fault {
                self.finish_session_teardown(session, fault, false);
            }
        }
    }

    fn run_rx_worker(self: Arc<Self>, session: Arc<UsbSerialSession>) {
        let mut buf = [0u8; USB_SERIAL_RX_CHUNK];
        loop {
            if !self.is_session_active(&session) {
                self.finish_session_teardown(session, TxFault::Io, true);
                break;
            }
            match session.ops.bulk_in(&mut buf) {
                Ok(0) => crate::task::yield_now(),
                Ok(actual) => {
                    if !self.push_rx_for_session(&session, &buf[..actual.min(buf.len())]) {
                        self.finish_session_teardown(session, TxFault::Io, true);
                        break;
                    }
                }
                Err(err) => {
                    let fault = TxFault::from_starry(&err);
                    self.finish_session_teardown(session, fault, true);
                    warn!(
                        "usb-serial: ttyUSB{} RX worker stopped: {err:?}",
                        self.index
                    );
                    break;
                }
            }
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
        let current = match &self.session.lock().slot {
            SessionSlot::Active(s) => Some(Arc::clone(s)),
            SessionSlot::Closing { session, .. } => session.clone(),
            SessionSlot::Detached => None,
        };
        if let Some(session) = current {
            self.finish_session_teardown(session, TxFault::from_vfs(err), false);
        }
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn rx_worker_gen_for_test(&self) -> Option<u64> {
        self.session.lock().rx_worker_gen
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn input_source_for_test(&self) -> Arc<PollSet> {
        Arc::clone(&self.input_source)
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn set_before_fail_tx_hook(&self, hook: Option<SessionHook>) {
        *self.on_before_fail_tx.lock().unwrap() = hook;
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn set_after_take_closing_hook(&self, hook: Option<SessionHook>) {
        *self.on_after_take_closing.lock().unwrap() = hook;
    }

    #[cfg(all(test, not(axtest)))]
    fn invoke_before_fail_tx_hook(&self, generation: u64) {
        let hook = self.on_before_fail_tx.lock().unwrap().take();
        if let Some(f) = hook {
            f(generation);
        }
    }

    #[cfg(all(test, not(axtest)))]
    fn invoke_after_take_closing_hook(&self, generation: u64) {
        let hook = self.on_after_take_closing.lock().unwrap().take();
        if let Some(f) = hook {
            f(generation);
        }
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

    fn capture_write_session(&self) -> TxWriteSession {
        self.backend.capture_write_session()
    }

    fn with_tx<R>(&self, f: impl FnOnce(&mut dyn TxWindow) -> R) -> StarryResult<R> {
        self.backend.with_tx_in_session(TxWriteSession::ANY, f)
    }

    fn with_tx_in_session<R>(
        &self,
        session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> StarryResult<R> {
        self.backend.with_tx_in_session(session, f)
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
    use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
    use core::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };
    use std::{
        sync::{Condvar, Mutex as StdMutex},
        thread,
    };

    use axpoll_set::PollSet;
    use super::{
        ProcessMode, Terminal, Tty, TtyConfig, UsbSerialBackendState, UsbSerialTtyDriver,
        UsbSerialWriter,
    };
    use ax_fs_ng::file::{StagedWritePolicy, write_staged};
    use ax_io::{IoBuf, Read};
    use axfs_ng_vfs::VfsError;
    use axpoll::{IoEvents, PollRegistrar, SharedObserver};

    use super::{
        USB_SERIAL_TX_CHUNK, UsbSerialPortProvider, UsbSerialSessionOps, UsbWorkerSpawner,
        new_test_usb_serial_pair, new_test_usb_serial_writer,
    };
    use crate::{
        StarryError, StarryResult,
        pseudofs::dev::tty::terminal::{
            ldisc::{TtyRead, TtyWrite, TxWriteSession, write_tty_output},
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
        enable_rx: bool,
        tx_spawns: AtomicUsize,
        rx_spawns: AtomicUsize,
        active_rx: Arc<AtomicUsize>,
    }

    impl StdThreadSpawner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                enable_rx: false,
                tx_spawns: AtomicUsize::new(0),
                rx_spawns: AtomicUsize::new(0),
                active_rx: Arc::new(AtomicUsize::new(0)),
            })
        }

        fn with_rx() -> Arc<Self> {
            Arc::new(Self {
                enable_rx: true,
                tx_spawns: AtomicUsize::new(0),
                rx_spawns: AtomicUsize::new(0),
                active_rx: Arc::new(AtomicUsize::new(0)),
            })
        }

        fn active_rx_workers(&self) -> usize {
            self.active_rx.load(Ordering::Acquire)
        }
    }

    impl UsbWorkerSpawner for StdThreadSpawner {
        fn spawn_rx(&self, task: Box<dyn FnOnce() + Send + 'static>) -> bool {
            if !self.enable_rx {
                return false;
            }
            self.rx_spawns.fetch_add(1, Ordering::AcqRel);
            let active = self.active_rx.clone();
            active.fetch_add(1, Ordering::AcqRel);
            thread::spawn(move || {
                struct ActiveGuard(Arc<AtomicUsize>);
                impl Drop for ActiveGuard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                let _guard = ActiveGuard(active);
                task();
            });
            true
        }

        fn spawn_tx(&self, task: Box<dyn FnOnce() + Send + 'static>) {
            self.tx_spawns.fetch_add(1, Ordering::AcqRel);
            thread::spawn(task);
        }
    }

    enum BulkInAction {
        Data(Vec<u8>),
        Error(VfsError),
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
        rx_blocked: bool,
        rx_calls: usize,
        rx_actions: VecDeque<BulkInAction>,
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
                    rx_blocked: false,
                    rx_calls: 0,
                    rx_actions: VecDeque::new(),
                }),
                cv: Condvar::new(),
            })
        }

        fn push_rx_action(&self, action: BulkInAction) {
            let mut st = self.state.lock().unwrap();
            st.rx_actions.push_back(action);
            self.cv.notify_all();
        }

        fn set_rx_blocked(&self, blocked: bool) {
            let mut st = self.state.lock().unwrap();
            st.rx_blocked = blocked;
            self.cv.notify_all();
        }

        fn wait_until_entered_bulk_in(&self, expected_calls: usize) {
            let mut st = self.state.lock().unwrap();
            let (guard, timeout) = self
                .cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| s.rx_calls < expected_calls)
                .unwrap();
            st = guard;
            assert!(
                !timeout.timed_out(),
                "timed out waiting for bulk_in call #{expected_calls} (saw {})",
                st.rx_calls
            );
        }

        fn bulk_out_calls(&self) -> usize {
            self.state.lock().unwrap().bulk_out_calls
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
        fn bulk_in(&self, buf: &mut [u8]) -> StarryResult<usize> {
            let mut st = self.state.lock().unwrap();
            st.rx_calls += 1;
            self.cv.notify_all();
            while st.rx_blocked && st.rx_actions.is_empty() {
                st = self.cv.wait(st).unwrap();
            }
            let action = st
                .rx_actions
                .pop_front()
                .unwrap_or(BulkInAction::Error(VfsError::Io));
            match action {
                BulkInAction::Data(bytes) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                BulkInAction::Error(err) => Err(StarryError::from(err)),
            }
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

    /// Barrier 1: old TX already selected G1 and failed `bulk_out`, paused
    /// right before committing teardown (`fail_session_tx`), while G1's RX
    /// finishes tearing down G1 and a concurrent reopen installs G2.
    ///
    /// Releasing the stale G1 TX callback must have zero effect on G2:
    /// G2 stays readable/writable, gets no spurious HUP/ERR wake, keeps its
    /// queued RX data intact, keeps exactly one active RX worker, sends TX
    /// once, and completes `drain()`.
    #[test]
    fn usb_barrier_stale_tx_fault_before_commit_does_not_disrupt_reopened_g2() {
        let session1 = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
        session1.set_rx_blocked(true);
        let session2 = FakeBlockingSession::new(false, []);
        session2.set_rx_blocked(true);

        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let spawner = StdThreadSpawner::with_rx();
        let (mut reader, writer, backend) =
            new_test_usb_serial_pair(1024, provider, spawner.clone());

        writer.open().unwrap();
        let gen1 = backend.current_session_gen_for_test();
        session1.wait_until_entered_bulk_in(1);
        assert_eq!(spawner.active_rx_workers(), 1);
        assert_eq!(backend.rx_worker_gen_for_test(), Some(gen1));

        // Deterministic barrier pausing G1's TX worker right after `bulk_out`
        // returned Err(Io) and right before `fail_session_tx` commits closing.
        let gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
        let gate_hook = gate.clone();
        backend.set_before_fail_tx_hook(Some(Box::new(move |gen_id| {
            assert_eq!(gen_id, gen1);
            let (lock, cv) = &*gate_hook;
            let mut st = lock.lock().unwrap();
            st.0 = true;
            cv.notify_all();
            while !st.1 {
                st = cv.wait(st).unwrap();
            }
        })));

        // Start G1 TX -> fails -> hits barrier while STILL holding output_lock.
        assert_eq!(write_tty_output(&writer, None, b"G1_FAIL").unwrap(), 7);
        session1.wait_until_entered_bulk_out(1);
        session1.set_blocked(false);
        {
            let (lock, cv) = &*gate;
            let st = lock.lock().unwrap();
            let (_guard, timeout) = cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
                .unwrap();
            assert!(!timeout.timed_out(), "G1 TX worker must reach fail barrier");
        }

        // While G1 TX is paused at the barrier (holding output_lock), G1 RX
        // disconnects and completes teardown without waiting on output_lock.
        session1.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(
            || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
            "G1 RX teardown must finish without waiting on G1 TX output_lock",
        );

        // Concurrent reopen installs G2 and spawns G2's single RX worker.
        writer.open().unwrap();
        let gen2 = backend.current_session_gen_for_test();
        assert_ne!(gen2, gen1);
        session2.wait_until_entered_bulk_in(1);
        assert_eq!(spawner.active_rx_workers(), 1);
        assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));

        // Deliver G2 RX payload before releasing G1's stale TX callback.
        session2.push_rx_action(BulkInAction::Data(b"G2_RX_INTACT".to_vec()));
        session2.wait_until_entered_bulk_in(2);

        // Register HUP/ERR observers on BOTH input and output PollSets for G2.
        let in_source = backend.input_source_for_test();
        let out_source = writer.tx_poll_source().unwrap();
        let in_hup_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let out_hup_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let w_in = core::task::Waker::from(in_hup_flag.clone());
        let w_out = core::task::Waker::from(out_hup_flag.clone());
        let mut reg_in = PollRegistrar::<SharedObserver>::new(&w_in);
        let mut reg_out = PollRegistrar::<SharedObserver>::new(&w_out);
        unsafe {
            reg_in.register(in_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
            reg_out.register(out_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
        }

        // Enqueue G2 TX while G1 TX is still paused, then release Barrier 1.
        assert_eq!(write_tty_output(&writer, None, b"G2_TX_ONCE").unwrap(), 10);
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }

        // G2 TX drains cleanly once G1 releases output_lock, and stale G1
        // teardown has ZERO effect on G2.
        session2.wait_until_sent_len(10);
        writer.drain().unwrap();

        assert!(!writer.tx_faulted());
        assert!(writer.poll_write());
        assert!(writer.with_tx(|w| w.room() > 0).unwrap());
        assert_eq!(backend.current_session_gen_for_test(), gen2);
        assert!(
            !in_hup_flag.0.load(Ordering::Acquire),
            "stale G1 TX fault must not broadcast HUP/ERR to G2 input observers"
        );
        assert!(
            !out_hup_flag.0.load(Ordering::Acquire),
            "stale G1 TX fault must not broadcast HUP/ERR to G2 output observers"
        );
        assert_eq!(spawner.active_rx_workers(), 1);
        assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));
        assert_eq!(session2.sent(), b"G2_TX_ONCE");
        assert_eq!(session2.bulk_out_calls(), 1);

        // G2's RX bytes must remain intact and readable.
        let mut rx_buf = [0u8; 32];
        let n = reader.read(&mut rx_buf);
        assert_eq!(&rx_buf[..n], b"G2_RX_INTACT");

        // Cleanly shut down G2's RX thread before test exits.
        session2.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(|| spawner.active_rx_workers() == 0, "G2 RX worker exit");
    }

    /// Barrier 2: G1's RX worker has taken G1 out of the session slot into
    /// `Closing(G1)` and dropped G1 outside locks, paused before finalizing
    /// `Closing(G1) -> Detached`.
    ///
    /// Concurrent `open()` during `Closing(G1)` must be rejected with
    /// `ResourceBusy` (retryable) rather than installing G2 early; once G1
    /// finishes cleanup, retrying `open()` installs G2 cleanly with intact
    /// RX/TX, no spurious HUP/ERR, a single RX worker, single TX send, and
    /// working `drain()`.
    #[test]
    fn usb_barrier_closing_rejects_reopen_until_rx_cleanup_commits_then_g2_succeeds() {
        let session1 = FakeBlockingSession::new(false, []);
        session1.set_rx_blocked(true);
        let session2 = FakeBlockingSession::new(false, []);
        session2.set_rx_blocked(true);

        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let spawner = StdThreadSpawner::with_rx();
        let (mut reader, writer, backend) =
            new_test_usb_serial_pair(1024, provider, spawner.clone());

        writer.open().unwrap();
        let gen1 = backend.current_session_gen_for_test();
        session1.wait_until_entered_bulk_in(1);
        assert_eq!(spawner.active_rx_workers(), 1);

        // Leave unread G1 RX bytes in rx_queue to verify teardown clears them.
        session1.push_rx_action(BulkInAction::Data(b"STALE_G1_RX".to_vec()));
        session1.wait_until_entered_bulk_in(2);

        // Deterministic barrier pausing G1's RX worker right after taking G1
        // out of `Closing(G1)` and before committing `Closing(G1) -> Detached`.
        let gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
        let gate_hook = gate.clone();
        backend.set_after_take_closing_hook(Some(Box::new(move |gen_id| {
            assert_eq!(gen_id, gen1);
            let (lock, cv) = &*gate_hook;
            let mut st = lock.lock().unwrap();
            st.0 = true;
            cv.notify_all();
            while !st.1 {
                st = cv.wait(st).unwrap();
            }
        })));

        // Trigger G1 RX disconnect and wait until RX reaches Barrier 2.
        session1.push_rx_action(BulkInAction::Error(VfsError::Io));
        {
            let (lock, cv) = &*gate;
            let st = lock.lock().unwrap();
            let (_guard, timeout) = cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
                .unwrap();
            assert!(
                !timeout.timed_out(),
                "G1 RX worker must reach Closing barrier"
            );
        }

        // Concurrent reopen attempt while `Closing(G1)` is in progress MUST be
        // rejected with `ResourceBusy` and must NOT attach session2 yet.
        assert!(matches!(writer.open(), Err(StarryError::ResourceBusy)));
        assert!(writer.tx_faulted());
        assert!(!writer.poll_write());
        assert_eq!(spawner.active_rx_workers(), 1);
        assert_eq!(backend.rx_worker_gen_for_test(), Some(gen1));

        // Release Barrier 2 so G1 finishes committing `Closing(G1) -> Detached`.
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }
        wait_until(
            || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
            "G1 RX worker must finish Closing -> Detached",
        );

        // Retry reopen now succeeds and installs G2 cleanly.
        writer.open().unwrap();
        let gen2 = backend.current_session_gen_for_test();
        assert_ne!(gen2, gen1);
        session2.wait_until_entered_bulk_in(1);
        assert_eq!(spawner.active_rx_workers(), 1);
        assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));

        let in_source = backend.input_source_for_test();
        let out_source = writer.tx_poll_source().unwrap();
        let in_hup_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let out_hup_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let w_in = core::task::Waker::from(in_hup_flag.clone());
        let w_out = core::task::Waker::from(out_hup_flag.clone());
        let mut reg_in = PollRegistrar::<SharedObserver>::new(&w_in);
        let mut reg_out = PollRegistrar::<SharedObserver>::new(&w_out);
        unsafe {
            reg_in.register(in_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
            reg_out.register(out_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
        }

        // Deliver G2 RX and verify stale G1 RX bytes were cleared.
        session2.push_rx_action(BulkInAction::Data(b"FRESH_G2_RX".to_vec()));
        session2.wait_until_entered_bulk_in(2);
        let mut rx_buf = [0u8; 32];
        let n = reader.read(&mut rx_buf);
        assert_eq!(&rx_buf[..n], b"FRESH_G2_RX");

        // Verify G2 TX works once, drain completes, and no spurious HUP/ERR.
        assert_eq!(write_tty_output(&writer, None, b"G2_TX_CLEAN").unwrap(), 11);
        session2.wait_until_sent_len(11);
        writer.drain().unwrap();

        assert!(!writer.tx_faulted());
        assert!(writer.poll_write());
        assert!(!in_hup_flag.0.load(Ordering::Acquire));
        assert!(!out_hup_flag.0.load(Ordering::Acquire));
        assert_eq!(spawner.active_rx_workers(), 1);
        assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));
        assert_eq!(session2.sent(), b"G2_TX_CLEAN");
        assert_eq!(session2.bulk_out_calls(), 1);

        // Clean shutdown of G2's RX worker.
        session2.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(|| spawner.active_rx_workers() == 0, "G2 RX worker exit");
    }

    fn new_test_usb_tty(
        queue_cap: usize,
        provider: Arc<dyn UsbSerialPortProvider>,
        spawner: Arc<dyn UsbWorkerSpawner>,
    ) -> (Arc<UsbSerialTtyDriver>, UsbSerialWriter, Arc<UsbSerialBackendState>) {
        let (reader, writer, backend) = new_test_usb_serial_pair(queue_cap, provider, spawner);
        let terminal = Arc::new(Terminal::default());
        let tty = Tty::new(
            terminal,
            super::super::TtyOrigin::Hardware,
            TtyConfig {
                reader,
                writer: writer.clone(),
                process_mode: ProcessMode::Passive(backend.input_source.clone()),
            },
        );
        (tty, writer, backend)
    }

    /// Runs a staged blocking write through the real `Tty::run_write_session` +
    /// `write_staged(StreamProgressFirst)` + `Tty::write_at` retry loop,
    /// pausing at `retry_gate` right after waking from a full-queue wait and
    /// right before re-entering `Tty::write_at`.
    fn run_staged_write_with_retry_barrier(
        tty: Arc<UsbSerialTtyDriver>,
        tx_source: Arc<PollSet>,
        payload: Vec<u8>,
        retry_gate: Arc<(StdMutex<(bool, bool)>, Condvar)>,
    ) -> StarryResult<usize> {
        use crate::device::DeviceDriver;

        let mut src = SliceSrc {
            bytes: &payload,
            pos: 0,
        };
        let mut scratch = [0u8; 64];
        let mut barrier_used = false;
        let mut run = || {
            write_staged(
                &mut src,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| loop {
                    match tty.write_at(slice, 0) {
                        Ok(n) => return Ok(n),
                        Err(VfsError::WouldBlock) => {
                            let woke = Arc::new(FlagWaker(AtomicBool::new(false)));
                            let waker = core::task::Waker::from(woke.clone());
                            let mut reg = PollRegistrar::<SharedObserver>::new(&waker);
                            unsafe {
                                reg.register(
                                    tx_source.as_ref(),
                                    IoEvents::OUT | IoEvents::HUP | IoEvents::ERR,
                                );
                            }
                            if !barrier_used {
                                barrier_used = true;
                                let (lock, cv) = &*retry_gate;
                                let mut st = lock.lock().unwrap();
                                st.0 = true;
                                cv.notify_all();
                                while !st.1 {
                                    st = cv.wait(st).unwrap();
                                }
                                // Wait until disconnect/reopen actually woke our observer.
                                wait_until(
                                    || woke.0.load(Ordering::Acquire),
                                    "blocked write observer must be woken before retry",
                                );
                            }
                        }
                        Err(err) => return Err(StarryError::from(err)),
                    }
                },
            )
        };
        tty.run_write_session_for_test(&mut run)
    }

    /// Barrier 3a (partial progress): G1 accepts a prefix until its TX queue is
    /// full and the staged write blocks waiting for space. Before the writer
    /// retries, G1 disconnects via RX and another thread reopens G2 (`open()`
    /// does not take `write_lock`). The stale retry must fail generation check
    /// under `tx_queue` lock and `StreamProgressFirst` must return ONLY G1's
    /// prefix, leaving G2 untouched and ready for independent writes + drain.
    #[test]
    fn usb_barrier_blocked_write_partial_progress_does_not_leak_suffix_to_reopened_g2() {
        use crate::device::DeviceDriver;

        let session1 = FakeBlockingSession::new(true, []);
        session1.set_rx_blocked(true);
        let session2 = FakeBlockingSession::new(false, []);
        session2.set_rx_blocked(true);

        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let spawner = StdThreadSpawner::with_rx();
        let (tty, writer, backend) = new_test_usb_tty(128, provider, spawner.clone());

        tty.open(false).unwrap();
        let gen1 = backend.current_session_gen_for_test();
        session1.wait_until_entered_bulk_in(1);

        let retry_gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
        let payload = vec![b'A'; 320];
        let writer_handle = {
            let tty = tty.clone();
            let tx_source = writer.tx_poll_source().unwrap();
            let gate = retry_gate.clone();
            thread::spawn(move || {
                run_staged_write_with_retry_barrier(tty, tx_source, payload, gate)
            })
        };

        // Wait until G1 accepted the prefix and the writer hit the full-queue
        // wait barrier before its retry.
        session1.wait_until_entered_bulk_out(1);
        {
            let (lock, cv) = &*retry_gate;
            let st = lock.lock().unwrap();
            let (_guard, timeout) = cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
                .unwrap();
            assert!(
                !timeout.timed_out(),
                "blocked write must reach full-queue retry barrier on G1"
            );
        }

        // While the writer is paused before retry (still holding `write_lock`),
        // G1 disconnects and another thread opens G2.
        session1.set_blocked(false);
        session1.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(
            || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
            "G1 RX teardown before G2 reopen",
        );

        tty.open(false).unwrap();
        let gen2 = backend.current_session_gen_for_test();
        assert_ne!(gen2, gen1);
        session2.wait_until_entered_bulk_in(1);

        // Release the blocked writer to retry against now-active G2.
        {
            let (lock, cv) = &*retry_gate;
            let mut st = lock.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }

        let committed = writer_handle
            .join()
            .unwrap()
            .expect("partial-progress write must return G1 prefix via StreamProgressFirst");
        assert!(
            committed > 0 && committed < 320,
            "stale G1 write must return only the prefix accepted by G1, got {committed}"
        );

        // G2 must receive ZERO suffix bytes from the old G1 write.
        assert!(
            session2.sent().is_empty(),
            "G2 must not receive staged suffix from G1, got {:?}",
            session2.sent()
        );
        assert_eq!(session2.bulk_out_calls(), 0);

        // An independent new write on G2 succeeds cleanly and drains once.
        let mut run_g2 = || -> StarryResult<usize> {
            let mut src = SliceSrc {
                bytes: b"G2_FRESH_WRITE",
                pos: 0,
            };
            let mut scratch = [0u8; 32];
            write_staged(
                &mut src,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| tty.write_at(slice, 0).map_err(StarryError::from),
            )
        };
        assert_eq!(tty.run_write_session_for_test(&mut run_g2).unwrap(), 14);
        session2.wait_until_sent_len(14);
        writer.drain().unwrap();
        assert_eq!(session2.sent(), b"G2_FRESH_WRITE");
        assert_eq!(session2.bulk_out_calls(), 1);

        session2.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(|| spawner.active_rx_workers() == 0, "G2 RX worker exit");
    }

    /// Barrier 3b (zero progress): G1's TX queue is already full when a new
    /// write session starts (pinning G1), so the first attempt returns
    /// `WouldBlock` with zero bytes committed. Before retry, G1 disconnects
    /// and G2 reopens. The stale retry must return `Err(Io)` (never sending to
    /// G2), while G2 remains healthy for independent writes + drain.
    #[test]
    fn usb_barrier_blocked_write_zero_progress_errors_after_g1_disconnect_and_g2_reopen() {
        use crate::device::DeviceDriver;

        let session1 = FakeBlockingSession::new(true, []);
        session1.set_rx_blocked(true);
        let session2 = FakeBlockingSession::new(false, []);
        session2.set_rx_blocked(true);

        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let spawner = StdThreadSpawner::with_rx();
        let (tty, writer, backend) = new_test_usb_tty(64, provider, spawner.clone());

        tty.open(false).unwrap();
        let gen1 = backend.current_session_gen_for_test();
        session1.wait_until_entered_bulk_in(1);

        // Fill G1's TX queue completely (one in-flight chunk + full 64-byte queue).
        assert_eq!(write_tty_output(&writer, None, &[b'P'; 64]).unwrap(), 64);
        session1.wait_until_entered_bulk_out(1);
        assert_eq!(write_tty_output(&writer, None, &[b'Q'; 64]).unwrap(), 64);
        assert!(!writer.poll_write(), "G1 TX queue must be full");

        let retry_gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
        let writer_handle = {
            let tty = tty.clone();
            let tx_source = writer.tx_poll_source().unwrap();
            let gate = retry_gate.clone();
            thread::spawn(move || {
                run_staged_write_with_retry_barrier(tty, tx_source, b"STALE_ZERO".to_vec(), gate)
            })
        };

        {
            let (lock, cv) = &*retry_gate;
            let st = lock.lock().unwrap();
            let (_guard, timeout) = cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
                .unwrap();
            assert!(
                !timeout.timed_out(),
                "zero-progress write must reach full-queue retry barrier on G1"
            );
        }

        // Disconnect G1 and reopen G2 before releasing the retry barrier.
        session1.set_blocked(false);
        session1.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(
            || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
            "G1 RX teardown before G2 reopen",
        );

        tty.open(false).unwrap();
        let gen2 = backend.current_session_gen_for_test();
        assert_ne!(gen2, gen1);
        session2.wait_until_entered_bulk_in(1);

        {
            let (lock, cv) = &*retry_gate;
            let mut st = lock.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }

        let err = writer_handle
            .join()
            .unwrap()
            .expect_err("zero-progress write across G1->G2 must fail with Io");
        assert!(
            matches!(err, StarryError::Vfs(axfs_ng_vfs::VfsError::Io) | StarryError::Io),
            "expected Io, got {err:?}"
        );

        assert!(
            session2.sent().is_empty(),
            "G2 must receive zero bytes from stale zero-progress G1 write"
        );
        assert_eq!(session2.bulk_out_calls(), 0);

        let mut run_g2 = || -> StarryResult<usize> {
            let mut src = SliceSrc {
                bytes: b"G2_ONLY_NEW",
                pos: 0,
            };
            let mut scratch = [0u8; 32];
            write_staged(
                &mut src,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| tty.write_at(slice, 0).map_err(StarryError::from),
            )
        };
        assert_eq!(tty.run_write_session_for_test(&mut run_g2).unwrap(), 11);
        session2.wait_until_sent_len(11);
        writer.drain().unwrap();
        assert_eq!(session2.sent(), b"G2_ONLY_NEW");
        assert_eq!(session2.bulk_out_calls(), 1);

        session2.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(|| spawner.active_rx_workers() == 0, "G2 RX worker exit");
    }

    /// Barrier 3c (pre-lock contention across G1->G2): Writer A holds the
    /// endpoint write lock while waiting on G1's full TX queue. Writer B calls
    /// into `Tty::run_write_session` on G1, captures G1's generation BEFORE
    /// blocking on the write lock, and waits for A to release the lock. While B
    /// is queued on the write lock, G1 disconnects and another thread opens G2,
    /// then A finishes and releases the lock. When B finally acquires the write
    /// lock, it publishes its pre-lock G1 snapshot so its first commit fails with
    /// `Io` without sending a single byte to G2, while a fresh write on G2
    /// succeeds and drains cleanly.
    #[test]
    fn usb_barrier_write_waiting_on_write_lock_during_g1_disconnect_and_g2_reopen_errors_without_leaking()
    {
        use crate::device::DeviceDriver;

        let session1 = FakeBlockingSession::new(true, []);
        session1.set_rx_blocked(true);
        let session2 = FakeBlockingSession::new(false, []);
        session2.set_rx_blocked(true);

        let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
        let spawner = StdThreadSpawner::with_rx();
        let (tty, writer, backend) = new_test_usb_tty(64, provider, spawner.clone());

        tty.open(false).unwrap();
        let gen1 = backend.current_session_gen_for_test();
        session1.wait_until_entered_bulk_in(1);

        // Simulated endpoint `write_lock` held by Writer A while Writer B
        // contends for it inside the shared `Tty::run_write_session` path.
        let sim_write_lock = Arc::new(StdMutex::new(()));
        let a_holding_gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
        let b_waiting_gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));

        // Writer A acquires `sim_write_lock` first, writes a prefix into G1,
        // and pauses while holding the lock until G1 disconnects and G2 opens.
        let writer_a = {
            let tty = tty.clone();
            let sim_lock = sim_write_lock.clone();
            let a_gate = a_holding_gate.clone();
            thread::spawn(move || {
                let mut run_a = || -> StarryResult<usize> {
                    assert_eq!(tty.write_at(&[b'A'; 64], 0).unwrap(), 64);
                    {
                        let (lock, cv) = &*a_gate;
                        let mut st = lock.lock().unwrap();
                        st.0 = true;
                        cv.notify_all();
                        while !st.1 {
                            st = cv.wait(st).unwrap();
                        }
                    }
                    // Stale retry after G1->G2 must fail generation check.
                    let err = tty
                        .write_at(b"A_SUFFIX", 0)
                        .expect_err("A's stale retry must fail after G2 reopen");
                    assert_eq!(err, VfsError::Io);
                    Ok(64)
                };
                tty.run_write_session_with_lock_for_test(
                    || Ok(sim_lock.lock().unwrap()),
                    &mut run_a,
                )
            })
        };

        // Wait until Writer A holds `sim_write_lock` and has written into G1.
        session1.wait_until_entered_bulk_out(1);
        {
            let (lock, cv) = &*a_holding_gate;
            let st = lock.lock().unwrap();
            let (_g, timeout) = cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
                .unwrap();
            assert!(!timeout.timed_out(), "Writer A must hold write_lock on G1");
        }

        // Verify a failed lock acquisition never publishes a stale session.
        let mut unused_run = || -> StarryResult<usize> { unreachable!("lock acquisition failed") };
        assert!(matches!(
            tty.run_write_session_with_lock_for_test::<()>(
                || Err(StarryError::WouldBlock),
                &mut unused_run,
            ),
            Err(StarryError::WouldBlock)
        ));
        assert_eq!(tty.active_write_session_for_test(), TxWriteSession::pinned(gen1));

        // Writer B enters `run_write_session` on G1: captures G1's session
        // BEFORE blocking on `sim_write_lock` (held by A).
        let writer_b = {
            let tty = tty.clone();
            let sim_lock = sim_write_lock.clone();
            let b_gate = b_waiting_gate.clone();
            thread::spawn(move || {
                let mut run_b = || -> StarryResult<usize> {
                    let mut src = SliceSrc {
                        bytes: b"B_WHOLE_COMMAND_FOR_G1",
                        pos: 0,
                    };
                    let mut scratch = [0u8; 64];
                    write_staged(
                        &mut src,
                        &mut scratch,
                        StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                        |slice| tty.write_at(slice, 0).map_err(StarryError::from),
                    )
                };
                tty.run_write_session_with_lock_for_test(
                    || {
                        // Signal that B has already captured G1's session and is
                        // now contending for `write_lock`.
                        {
                            let (lock, cv) = &*b_gate;
                            let mut st = lock.lock().unwrap();
                            st.0 = true;
                            cv.notify_all();
                        }
                        let guard = sim_lock.lock().unwrap();
                        // Ensure G2 reopen completed before B runs its body.
                        let (lock, cv) = &*b_gate;
                        let mut st = lock.lock().unwrap();
                        while !st.1 {
                            st = cv.wait(st).unwrap();
                        }
                        Ok(guard)
                    },
                    &mut run_b,
                )
            })
        };

        // Wait until B has captured G1 and entered lock contention.
        {
            let (lock, cv) = &*b_waiting_gate;
            let st = lock.lock().unwrap();
            let (_g, timeout) = cv
                .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
                .unwrap();
            assert!(
                !timeout.timed_out(),
                "Writer B must capture G1 before waiting on write_lock"
            );
        }

        // Disconnect G1 and reopen G2 while A still holds `write_lock` and B is
        // waiting to acquire it.
        session1.set_blocked(false);
        session1.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(
            || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
            "G1 RX teardown before G2 reopen",
        );

        tty.open(false).unwrap();
        let gen2 = backend.current_session_gen_for_test();
        assert_ne!(gen2, gen1);
        session2.wait_until_entered_bulk_in(1);

        // Release A so it drops `write_lock`, and release B's post-reopen gate.
        {
            let (lock, cv) = &*a_holding_gate;
            let mut st = lock.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }
        {
            let (lock, cv) = &*b_waiting_gate;
            let mut st = lock.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }

        assert_eq!(writer_a.join().unwrap().unwrap(), 64);

        let b_err = writer_b
            .join()
            .unwrap()
            .expect_err("Writer B captured G1 before lock wait and must fail with Io under G2");
        assert!(
            matches!(b_err, StarryError::Vfs(axfs_ng_vfs::VfsError::Io) | StarryError::Io),
            "expected Io for Writer B, got {b_err:?}"
        );
        assert_eq!(tty.active_write_session_for_test(), TxWriteSession::ANY);

        // G2 must receive ZERO bytes from either A or B.
        assert!(
            session2.sent().is_empty(),
            "G2 must not receive any bytes from Writer B, got {:?}",
            session2.sent()
        );
        assert_eq!(session2.bulk_out_calls(), 0);

        // An independent fresh write on G2 succeeds and drains cleanly.
        let mut run_c = || -> StarryResult<usize> {
            let mut src = SliceSrc {
                bytes: b"G2_INDEPENDENT",
                pos: 0,
            };
            let mut scratch = [0u8; 32];
            write_staged(
                &mut src,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| tty.write_at(slice, 0).map_err(StarryError::from),
            )
        };
        assert_eq!(
            tty.run_write_session_with_lock_for_test(
                || Ok(sim_write_lock.lock().unwrap()),
                &mut run_c,
            )
            .unwrap(),
            14
        );
        session2.wait_until_sent_len(14);
        writer.drain().unwrap();
        assert_eq!(session2.sent(), b"G2_INDEPENDENT");
        assert_eq!(session2.bulk_out_calls(), 1);

        session2.push_rx_action(BulkInAction::Error(VfsError::Io));
        wait_until(|| spawner.active_rx_workers() == 0, "G2 RX worker exit");
    }
}
