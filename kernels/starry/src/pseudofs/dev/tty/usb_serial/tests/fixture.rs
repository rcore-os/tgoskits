//! Shared test doubles, deterministic barriers, and helpers for USB serial tests.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use std::{
    sync::{Condvar, Mutex as StdMutex},
    thread,
};

use ax_fs_ng::file::{StagedWritePolicy, write_staged};
use ax_io::{IoBuf, Read};
use axfs_ng_vfs::VfsError;
use axpoll::{IoEvents, Role, Source};

use super::super::{
    ProcessMode, Terminal, Tty, TtyConfig, UsbSerialBackendState, UsbSerialPortProvider,
    UsbSerialSessionOps, UsbSerialTtyDriver, UsbSerialWriter, UsbWorkerSpawner,
    new_test_usb_serial_pair,
};
use crate::{
    StarryError, StarryResult,
    device::DeviceDriver,
    pseudofs::dev::tty::terminal::{
        ldisc::{TestInterruptLdisc, TtyWrite},
        termios::Termios2,
    },
};

pub(super) use crate::task::future::FlagWaker;

/// Deterministic two-phase rendezvous gate (`arrive` / `wait_arrived` / `release`)
/// that fixes concurrent thread ordering without sleeping.
pub(super) struct TestGate {
    state: StdMutex<(bool, bool)>,
    cv: Condvar,
}

impl TestGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new((false, false)),
            cv: Condvar::new(),
        })
    }

    pub(super) fn arrive_and_wait(&self) {
        let mut st = self.state.lock().unwrap();
        st.0 = true;
        self.cv.notify_all();
        while !st.1 {
            st = self.cv.wait(st).unwrap();
        }
    }

    pub(super) fn signal_arrived(&self) {
        let mut st = self.state.lock().unwrap();
        st.0 = true;
        self.cv.notify_all();
    }

    pub(super) fn wait_released(&self) {
        let mut st = self.state.lock().unwrap();
        while !st.1 {
            st = self.cv.wait(st).unwrap();
        }
    }

    pub(super) fn wait_arrived(&self, label: &str) {
        let st = self.state.lock().unwrap();
        let (_guard, timeout) = self
            .cv
            .wait_timeout_while(st, Duration::from_secs(3), |s| !s.0)
            .unwrap();
        assert!(!timeout.timed_out(), "timed out waiting for gate: {label}");
    }

    pub(super) fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }
}

pub(super) struct SliceSrc<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) pos: usize,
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

pub(super) struct StdThreadSpawner {
    enable_rx: bool,
    tx_spawns: AtomicUsize,
    rx_spawns: AtomicUsize,
    active_rx: Arc<AtomicUsize>,
}

impl StdThreadSpawner {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            enable_rx: false,
            tx_spawns: AtomicUsize::new(0),
            rx_spawns: AtomicUsize::new(0),
            active_rx: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub(super) fn with_rx() -> Arc<Self> {
        Arc::new(Self {
            enable_rx: true,
            tx_spawns: AtomicUsize::new(0),
            rx_spawns: AtomicUsize::new(0),
            active_rx: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub(super) fn active_rx_workers(&self) -> usize {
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

pub(super) enum BulkInAction {
    Data(Vec<u8>),
    Error(VfsError),
}

pub(super) enum BulkOutAction {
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
    baud_error: Option<VfsError>,
    rx_blocked: bool,
    rx_calls: usize,
    rx_actions: VecDeque<BulkInAction>,
}

pub(super) struct FakeBlockingSession {
    state: StdMutex<BlockingUsbState>,
    cv: Condvar,
}

impl FakeBlockingSession {
    pub(super) fn new(blocked: bool, actions: impl IntoIterator<Item = BulkOutAction>) -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(BlockingUsbState {
                blocked,
                in_bulk_out: 0,
                bulk_out_calls: 0,
                actions: actions.into_iter().collect(),
                sent: Vec::new(),
                baud_updates: Vec::new(),
                baud_error: None,
                rx_blocked: false,
                rx_calls: 0,
                rx_actions: VecDeque::new(),
            }),
            cv: Condvar::new(),
        })
    }

    pub(super) fn set_baud_error(&self, err: Option<VfsError>) {
        self.state.lock().unwrap().baud_error = err;
    }

    pub(super) fn push_rx_action(&self, action: BulkInAction) {
        let mut st = self.state.lock().unwrap();
        st.rx_actions.push_back(action);
        self.cv.notify_all();
    }

    pub(super) fn set_rx_blocked(&self, blocked: bool) {
        let mut st = self.state.lock().unwrap();
        st.rx_blocked = blocked;
        self.cv.notify_all();
    }

    pub(super) fn wait_until_entered_bulk_in(&self, expected_calls: usize) {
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

    pub(super) fn bulk_out_calls(&self) -> usize {
        self.state.lock().unwrap().bulk_out_calls
    }

    pub(super) fn in_bulk_out(&self) -> usize {
        self.state.lock().unwrap().in_bulk_out
    }

    pub(super) fn wait_until_entered_bulk_out(&self, expected_calls: usize) {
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

    pub(super) fn wait_until_sent_len(&self, target: usize) {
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

    pub(super) fn set_blocked(&self, blocked: bool) {
        let mut st = self.state.lock().unwrap();
        st.blocked = blocked;
        self.cv.notify_all();
    }

    pub(super) fn sent(&self) -> Vec<u8> {
        self.state.lock().unwrap().sent.clone()
    }

    pub(super) fn baud_updates(&self) -> Vec<u32> {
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
        let mut st = self.state.lock().unwrap();
        st.baud_updates.push(baudrate);
        if let Some(err) = st.baud_error {
            return Err(StarryError::from(err));
        }
        Ok(())
    }
}

pub(super) struct SequenceProvider {
    sessions: StdMutex<VecDeque<Arc<FakeBlockingSession>>>,
    attach_calls: AtomicUsize,
}

impl SequenceProvider {
    pub(super) fn new(sessions: impl IntoIterator<Item = Arc<FakeBlockingSession>>) -> Arc<Self> {
        Arc::new(Self {
            sessions: StdMutex::new(sessions.into_iter().collect()),
            attach_calls: AtomicUsize::new(0),
        })
    }

    pub(super) fn attach_calls(&self) -> usize {
        self.attach_calls.load(Ordering::Acquire)
    }
}

impl UsbSerialPortProvider for SequenceProvider {
    fn attach(&self, _index: usize, _baudrate: u32) -> StarryResult<Arc<dyn UsbSerialSessionOps>> {
        self.attach_calls.fetch_add(1, Ordering::AcqRel);
        self.sessions
            .lock()
            .unwrap()
            .pop_front()
            .map(|s| s as Arc<dyn UsbSerialSessionOps>)
            .ok_or(StarryError::NoSuchDevice)
    }
}

pub(super) fn wait_until(pred: impl Fn() -> bool, msg: &str) {
    let start = std::time::Instant::now();
    while !pred() {
        assert!(start.elapsed() < Duration::from_secs(3), "timeout: {msg}");
        thread::yield_now();
        thread::sleep(Duration::from_millis(1));
    }
}

pub(super) fn new_test_usb_tty(
    queue_cap: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
) -> (
    Arc<UsbSerialTtyDriver>,
    UsbSerialWriter,
    Arc<UsbSerialBackendState>,
) {
    let (reader, writer, backend) = new_test_usb_serial_pair(queue_cap, provider, spawner);
    let terminal = Arc::new(Terminal::default());
    let tty = Tty::new(
        terminal,
        super::super::super::TtyOrigin::Hardware,
        TtyConfig {
            reader,
            writer: writer.clone(),
            process_mode: ProcessMode::Passive(backend.input_source_for_test()),
        },
    );
    (tty, writer, backend)
}

/// Builds a USB serial test fixture wired to the real `InputReader` +
/// `EchoQueue` + `LineDiscipline::drive_input_locked` path with ECHO enabled
/// (matching `/dev/ttyUSB0`'s default `Termios2::default_b115200()`), plus a
/// `Tty` for running concurrent/subsequent user writes through `write_staged`.
pub(super) fn new_test_usb_echo_fixture(
    queue_cap: usize,
    provider: Arc<dyn UsbSerialPortProvider>,
    spawner: Arc<dyn UsbWorkerSpawner>,
) -> (
    TestInterruptLdisc<super::super::UsbSerialReader, UsbSerialWriter>,
    Arc<UsbSerialTtyDriver>,
    UsbSerialWriter,
    Arc<UsbSerialBackendState>,
) {
    let (reader, writer, backend) = new_test_usb_serial_pair(queue_cap, provider, spawner);
    let terminal = Arc::new(Terminal::default());
    *terminal.termios.lock_irqsave() = Arc::new(Termios2::default_b115200());
    assert!(
        terminal.load_termios().echo(),
        "default USB serial termios must enable ECHO"
    );
    let ldisc = TestInterruptLdisc::new(terminal.clone(), reader.clone(), writer.clone());
    let tty = Tty::new(
        terminal,
        super::super::super::TtyOrigin::Hardware,
        TtyConfig {
            reader,
            writer: writer.clone(),
            process_mode: ProcessMode::Passive(backend.input_source_for_test()),
        },
    );
    (ldisc, tty, writer, backend)
}

/// Executes a staged user write through the real `Tty::run_write_session` +
/// `write_staged(StreamProgressFirst)` + `Tty::write_at` path.
pub(super) fn staged_user_write(tty: &UsbSerialTtyDriver, payload: &[u8]) -> StarryResult<usize> {
    let mut run = || {
        let mut src = SliceSrc {
            bytes: payload,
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
    tty.run_write_session_for_test(&mut run)
}

/// Runs a staged blocking write through `Tty::run_write_session` +
/// `write_staged(StreamProgressFirst)` + `Tty::write_at`, pausing at
/// `retry_gate` right after registering on `tx_source` upon `WouldBlock` and
/// waiting until the observer is woken before retrying.
pub(super) fn run_staged_write_with_retry_barrier(
    tty: Arc<UsbSerialTtyDriver>,
    tx_source: Arc<Source>,
    payload: Vec<u8>,
    retry_gate: Arc<TestGate>,
) -> StarryResult<usize> {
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
                        let woke = FlagWaker::new();
                        let waker = Arc::new(core::task::Waker::from(woke.clone()));
                        let _sub = tx_source
                            .subscribe(
                                IoEvents::OUT | IoEvents::HUP | IoEvents::ERR,
                                Role::Shared,
                                waker,
                            )
                            .unwrap();
                        if !barrier_used {
                            barrier_used = true;
                            retry_gate.arrive_and_wait();
                            wait_until(
                                || woke.is_set(),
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

pub(super) fn disconnect_g1_and_reopen_g2(
    tty: &UsbSerialTtyDriver,
    backend: &UsbSerialBackendState,
    spawner: &StdThreadSpawner,
    session1: &FakeBlockingSession,
    session2: &FakeBlockingSession,
) -> u64 {
    let gen1 = backend.current_session_gen_for_test();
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
    gen2
}

pub(super) fn shutdown_rx_worker(session: &FakeBlockingSession, spawner: &StdThreadSpawner) {
    session.push_rx_action(BulkInAction::Error(VfsError::Io));
    wait_until(|| spawner.active_rx_workers() == 0, "RX worker exit");
}

pub(super) fn assert_clean_g2_write_and_drain(
    tty: &UsbSerialTtyDriver,
    writer: &UsbSerialWriter,
    session2: &FakeBlockingSession,
    payload: &[u8],
) {
    assert_eq!(staged_user_write(tty, payload).unwrap(), payload.len());
    session2.wait_until_sent_len(payload.len());
    writer.drain().unwrap();
    assert_eq!(session2.sent(), payload);
    assert_eq!(session2.bulk_out_calls(), 1);
}
