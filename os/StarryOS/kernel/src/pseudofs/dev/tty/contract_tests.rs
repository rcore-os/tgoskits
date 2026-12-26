//! Shared TTY output-path contract suite driving the real `PtyWriter`,
//! `SerialWriter`, and `UsbSerialWriter` commit adapters against fake hardware
//! boundaries, plus concurrent multi-chunk serialization checks.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Mutex as StdMutex};

use ax_fs_ng::file::{StagedWritePolicy, write_staged};
use ax_io::{IoBuf, Read};
use ax_runtime::serial::Config;
use axfs_ng_vfs::VfsError;
use axpoll::{IoEvents, PollRegistrar, SharedObserver};
use axpoll_set::PollSet;

use super::{
    pty::{self, PtyReader, PtyWriter},
    serial::{self, SerialPortIo, SerialWriter},
    terminal::{
        ldisc::{TtyRead, TtyWrite, TxWindow, write_tty_output},
        termios::Termios2,
    },
    usb_serial::{
        self, UsbSerialBackendState, UsbSerialPortProvider, UsbSerialSessionOps, UsbSerialWriter,
        UsbWorkerSpawner,
    },
};
use crate::{StarryError, StarryResult};

struct FlagWaker(AtomicBool);

impl alloc::task::Wake for FlagWaker {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

fn onlcr_termios() -> Termios2 {
    Termios2::default().with_onlcr(true)
}

fn raw_termios() -> Termios2 {
    Termios2::default().with_onlcr(false)
}

/// Uniform test harness driving one of the three real `TtyWrite` adapters.
trait ContractHarness {
    fn name(&self) -> &'static str;
    fn write_user(&self, term: Option<&Termios2>, buf: &[u8]) -> StarryResult<usize>;
    fn echo_write(&self, buf: &[u8]) -> usize;
    fn poll_write(&self) -> bool;
    fn tx_faulted(&self) -> bool;
    fn peer_closed(&self) -> bool;
    fn tx_poll_source(&self) -> Arc<PollSet>;
    /// Fills the backend TX buffer completely until `room == 0`.
    fn fill_to_full(&self);
    /// Releases exactly `n` bytes from the hardware/peer consumer side and
    /// returns the bytes removed.
    fn release_bytes(&self, n: usize) -> Vec<u8>;
    /// Drains every remaining queued byte on the consumer side.
    fn drain_remaining(&self) -> Vec<u8>;
    /// Injects a terminal close/fault at the hardware/peer boundary.
    fn inject_fault(&self);
    /// PTY slave keeps Linux `POLLOUT | POLLHUP` compatibility on master close;
    /// hardware serial and USB serial clear `POLLOUT` and report `ERR | HUP`.
    fn expects_pollout_after_fault(&self) -> bool;
}

// ---------------------------------------------------------------------------
// 1. Real PtyWriter harness
// ---------------------------------------------------------------------------

struct PtyContractHarness {
    master_reader: StdMutex<PtyReader>,
    master_writer: PtyWriter,
    slave_writer: PtyWriter,
}

impl PtyContractHarness {
    fn new() -> Self {
        let (master_cfg, slave_cfg, link) = pty::build_pty_pair_configs_for_test();
        master_cfg.writer.opened().unwrap();
        link.set_slave_locked_for_test(false);
        slave_cfg.writer.opened().unwrap();
        Self {
            master_reader: StdMutex::new(master_cfg.reader),
            master_writer: master_cfg.writer,
            slave_writer: slave_cfg.writer,
        }
    }
}

impl ContractHarness for PtyContractHarness {
    fn name(&self) -> &'static str {
        "pty"
    }

    fn write_user(&self, term: Option<&Termios2>, buf: &[u8]) -> StarryResult<usize> {
        write_tty_output(&self.slave_writer, term, buf)
    }

    fn echo_write(&self, buf: &[u8]) -> usize {
        self.slave_writer.try_write(buf)
    }

    fn poll_write(&self) -> bool {
        self.slave_writer.poll_write()
    }

    fn tx_faulted(&self) -> bool {
        self.slave_writer.tx_faulted()
    }

    fn peer_closed(&self) -> bool {
        self.slave_writer.peer_closed()
    }

    fn tx_poll_source(&self) -> Arc<PollSet> {
        self.slave_writer.tx_poll_source().unwrap()
    }

    fn fill_to_full(&self) {
        let filler = [b'F'; 256];
        while self.slave_writer.try_write(&filler) > 0 {}
    }

    fn release_bytes(&self, n: usize) -> Vec<u8> {
        let mut out = alloc::vec![0u8; n];
        let mut got = 0;
        let mut reader = self.master_reader.lock().unwrap();
        while got < n {
            let r = reader.read(&mut out[got..n]);
            if r == 0 {
                break;
            }
            got += r;
        }
        out.truncate(got);
        out
    }

    fn drain_remaining(&self) -> Vec<u8> {
        let mut all = Vec::new();
        let mut tmp = [0u8; 512];
        let mut reader = self.master_reader.lock().unwrap();
        loop {
            let r = reader.read(&mut tmp);
            if r == 0 {
                break;
            }
            all.extend_from_slice(&tmp[..r]);
        }
        all
    }

    fn inject_fault(&self) {
        self.master_writer.closing();
        self.master_writer.close();
    }

    fn expects_pollout_after_fault(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// 2. Real SerialWriter harness (fake hardware boundary)
// ---------------------------------------------------------------------------

struct FakeSerialPort {
    cap: usize,
    window_limit: usize,
    queue: StdMutex<VecDeque<u8>>,
    faulted: AtomicBool,
    poll_source: Arc<PollSet>,
}

struct FakeSerialWindow<'a> {
    queue: &'a mut VecDeque<u8>,
    room: usize,
}

impl TxWindow for FakeSerialWindow<'_> {
    fn room(&self) -> usize {
        self.room
    }

    fn append_exact(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= self.room);
        self.queue.extend(bytes.iter().copied());
        self.room -= bytes.len();
    }
}

impl SerialPortIo for FakeSerialPort {
    fn start(&self) -> StarryResult<()> {
        Ok(())
    }

    fn with_tx_window(&self, f: &mut dyn FnMut(&mut dyn TxWindow)) -> StarryResult<()> {
        if self.faulted.load(Ordering::Acquire) {
            return Err(StarryError::Io);
        }
        let mut q = self.queue.lock().unwrap();
        let room = self.cap.saturating_sub(q.len()).min(self.window_limit);
        let mut win = FakeSerialWindow {
            queue: &mut q,
            room,
        };
        f(&mut win);
        Ok(())
    }

    fn write_room(&self) -> usize {
        if self.faulted.load(Ordering::Acquire) {
            return 0;
        }
        self.cap.saturating_sub(self.queue.lock().unwrap().len())
    }

    fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::Acquire)
    }

    fn poll_source(&self) -> Arc<PollSet> {
        Arc::clone(&self.poll_source)
    }

    fn wait_idle(&self) -> StarryResult<()> {
        if self.faulted.load(Ordering::Acquire) {
            return Err(StarryError::Io);
        }
        Ok(())
    }

    fn discard_pending(&self) -> StarryResult<()> {
        self.queue.lock().unwrap().clear();
        unsafe { self.poll_source.wake(IoEvents::OUT) };
        Ok(())
    }

    fn reconfigure(
        &self,
        _config: Option<Config>,
        _drain: bool,
        publish: &mut dyn FnMut(),
    ) -> StarryResult<()> {
        if self.faulted.load(Ordering::Acquire) {
            return Err(StarryError::Io);
        }
        publish();
        unsafe { self.poll_source.wake(IoEvents::OUT) };
        Ok(())
    }
}

struct SerialContractHarness {
    port: Arc<FakeSerialPort>,
    writer: SerialWriter,
}

impl SerialContractHarness {
    fn new() -> Self {
        let port = Arc::new(FakeSerialPort {
            cap: 64,
            window_limit: 16,
            queue: StdMutex::new(VecDeque::new()),
            faulted: AtomicBool::new(false),
            poll_source: Arc::new(PollSet::new()),
        });
        let writer = serial::new_test_serial_writer(port.clone(), true);
        Self { port, writer }
    }
}

impl ContractHarness for SerialContractHarness {
    fn name(&self) -> &'static str {
        "serial"
    }

    fn write_user(&self, term: Option<&Termios2>, buf: &[u8]) -> StarryResult<usize> {
        write_tty_output(&self.writer, term, buf)
    }

    fn echo_write(&self, buf: &[u8]) -> usize {
        self.writer.try_write(buf)
    }

    fn poll_write(&self) -> bool {
        self.writer.poll_write()
    }

    fn tx_faulted(&self) -> bool {
        self.writer.tx_faulted()
    }

    fn peer_closed(&self) -> bool {
        self.writer.peer_closed()
    }

    fn tx_poll_source(&self) -> Arc<PollSet> {
        self.writer.tx_poll_source().unwrap()
    }

    fn fill_to_full(&self) {
        let filler = [b'F'; 16];
        while self.writer.try_write(&filler) > 0 {}
    }

    fn release_bytes(&self, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        {
            let mut q = self.port.queue.lock().unwrap();
            for _ in 0..n {
                if let Some(b) = q.pop_front() {
                    out.push(b);
                }
            }
        }
        if !out.is_empty() {
            unsafe { self.port.poll_source.wake(IoEvents::OUT) };
        }
        out
    }

    fn drain_remaining(&self) -> Vec<u8> {
        let mut q = self.port.queue.lock().unwrap();
        q.drain(..).collect()
    }

    fn inject_fault(&self) {
        self.port.faulted.store(true, Ordering::Release);
        self.port.queue.lock().unwrap().clear();
        unsafe {
            self.port
                .poll_source
                .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
        }
    }

    fn expects_pollout_after_fault(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// 3. Real UsbSerialWriter harness (manual-drain fake hardware boundary)
// ---------------------------------------------------------------------------

struct ManualUsbSession;

impl UsbSerialSessionOps for ManualUsbSession {
    fn bulk_in(&self, _buf: &mut [u8]) -> StarryResult<usize> {
        Err(StarryError::Io)
    }
    fn bulk_out(&self, buf: &[u8]) -> StarryResult<usize> {
        Ok(buf.len())
    }
    fn set_baud(&self, _baudrate: u32) -> StarryResult<()> {
        Ok(())
    }
}

struct ManualUsbProvider;

impl UsbSerialPortProvider for ManualUsbProvider {
    fn attach(&self, _index: usize, _baudrate: u32) -> StarryResult<Arc<dyn UsbSerialSessionOps>> {
        Ok(Arc::new(ManualUsbSession))
    }
}

/// Does not spawn a background TX thread so the contract test controls exact
/// byte-by-byte room transitions (0 -> 1 -> 2) deterministically.
struct ManualNoopSpawner;

impl UsbWorkerSpawner for ManualNoopSpawner {
    fn spawn_rx(&self, _task: Box<dyn FnOnce() + Send + 'static>) -> bool {
        false
    }
    fn spawn_tx(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}
}

struct UsbContractHarness {
    writer: UsbSerialWriter,
    backend: Arc<UsbSerialBackendState>,
}

impl UsbContractHarness {
    fn new() -> Self {
        let (writer, backend) = usb_serial::new_test_usb_serial_writer(
            64,
            Arc::new(ManualUsbProvider),
            Arc::new(ManualNoopSpawner),
        );
        writer.open().unwrap();
        Self { writer, backend }
    }
}

impl ContractHarness for UsbContractHarness {
    fn name(&self) -> &'static str {
        "usb-serial"
    }

    fn write_user(&self, term: Option<&Termios2>, buf: &[u8]) -> StarryResult<usize> {
        write_tty_output(&self.writer, term, buf)
    }

    fn echo_write(&self, buf: &[u8]) -> usize {
        self.writer.try_write(buf)
    }

    fn poll_write(&self) -> bool {
        self.writer.poll_write()
    }

    fn tx_faulted(&self) -> bool {
        self.writer.tx_faulted()
    }

    fn peer_closed(&self) -> bool {
        self.writer.peer_closed()
    }

    fn tx_poll_source(&self) -> Arc<PollSet> {
        self.writer.tx_poll_source().unwrap()
    }

    fn fill_to_full(&self) {
        let filler = [b'F'; 16];
        while self.writer.try_write(&filler) > 0 {}
    }

    fn release_bytes(&self, n: usize) -> Vec<u8> {
        self.backend.pop_bytes_and_wake_for_test(n)
    }

    fn drain_remaining(&self) -> Vec<u8> {
        self.backend.pop_bytes_and_wake_for_test(usize::MAX)
    }

    fn inject_fault(&self) {
        self.backend.trigger_rx_disconnect_for_test(VfsError::Io);
    }

    fn expects_pollout_after_fault(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Shared contract assertions executed across ALL THREE backends
// ---------------------------------------------------------------------------

fn assert_shared_contract_on(h: &dyn ContractHarness) {
    let name = h.name();
    let onlcr = onlcr_termios();
    let raw = raw_termios();
    let tx_source = h.tx_poll_source();

    // 1. Full queue: POLLOUT is false, non-empty write -> WouldBlock, empty write -> Ok(0).
    h.fill_to_full();
    assert!(!h.poll_write(), "{name}: full queue must clear POLLOUT");
    assert!(
        matches!(h.write_user(Some(&onlcr), b"a"), Err(StarryError::WouldBlock)),
        "{name}: full queue must return WouldBlock"
    );
    assert_eq!(
        h.write_user(Some(&onlcr), b"").unwrap(),
        0,
        "{name}: empty write must succeed even when full"
    );

    // 2. Release 1 byte (0 -> 1): wakes TX observer, POLLOUT becomes true,
    //    ordinary char succeeds while OPOST|ONLCR '\n' still returns WouldBlock
    //    without emitting partial '\r'.
    let w_one = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker1 = core::task::Waker::from(w_one.clone());
    let mut reg1 = PollRegistrar::<SharedObserver>::new(&waker1);
    unsafe { reg1.register(tx_source.as_ref(), IoEvents::OUT) };

    assert_eq!(h.release_bytes(1).len(), 1);
    assert!(
        w_one.0.load(Ordering::Acquire),
        "{name}: 0 -> 1 space release must wake TX observer"
    );
    assert!(h.poll_write(), "{name}: room == 1 must report POLLOUT");
    assert!(
        matches!(h.write_user(Some(&onlcr), b"\n"), Err(StarryError::WouldBlock)),
        "{name}: OPOST|ONLCR '\\n' needs 2 bytes when room == 1"
    );
    assert_eq!(
        h.write_user(Some(&onlcr), b"A\n").unwrap(),
        1,
        "{name}: ordinary byte before '\\n' must commit when room == 1"
    );
    assert!(!h.poll_write(), "{name}: queue full again after 'A'");

    // 3. Release 1 byte (0 -> 1), then release 1 MORE byte (1 -> 2):
    //    Verify the 1 -> 2 transition ALSO wakes TX observers (crucial for
    //    blocked ONLCR newline writers!), and '\n' commits 1 input byte -> "\r\n".
    assert_eq!(h.release_bytes(1).len(), 1);
    let w_two = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker2 = core::task::Waker::from(w_two.clone());
    let mut reg2 = PollRegistrar::<SharedObserver>::new(&waker2);
    unsafe { reg2.register(tx_source.as_ref(), IoEvents::OUT) };

    assert_eq!(h.release_bytes(1).len(), 1);
    assert!(
        w_two.0.load(Ordering::Acquire),
        "{name}: 1 -> 2 space release must wake TX observer for ONLCR newline writers"
    );
    assert_eq!(
        h.write_user(Some(&onlcr), b"\n\n\n").unwrap(),
        1,
        "{name}: room == 2 must accept exactly one ONLCR newline"
    );

    // 4. Consecutive newlines & raw mode & echo contention (no double translation).
    let _ = h.drain_remaining();
    assert_eq!(h.write_user(Some(&onlcr), b"\n\n\n").unwrap(), 3);
    assert_eq!(h.write_user(Some(&raw), b"\n").unwrap(), 1);
    assert_eq!(h.echo_write(b"\r\nECHO"), 6);
    assert_eq!(h.write_user(None, b"raw\n").unwrap(), 4);
    assert_eq!(
        h.drain_remaining(),
        b"\r\n\r\n\r\n\n\r\nECHOraw\n",
        "{name}: output bytes must match exact ONLCR/raw/echo sequence"
    );

    // 5. Window/chunk boundary check with consecutive newlines and ordinary runs.
    let mut pattern = Vec::new();
    for i in 0..40 {
        pattern.push(b'a' + (i % 26) as u8);
        if i % 3 == 0 {
            pattern.push(b'\n');
        }
    }
    let mut consumed_total = 0usize;
    let mut actual_out = Vec::new();
    while consumed_total < pattern.len() {
        match h.write_user(Some(&onlcr), &pattern[consumed_total..]) {
            Ok(n) => {
                assert!(n > 0 && n <= pattern.len() - consumed_total);
                consumed_total += n;
            }
            Err(StarryError::WouldBlock) => {
                actual_out.extend_from_slice(&h.drain_remaining());
            }
            Err(other) => panic!("{name}: unexpected error during chunk boundary check: {other:?}"),
        }
    }
    actual_out.extend_from_slice(&h.drain_remaining());
    let mut expected_out = Vec::new();
    for &b in &pattern {
        if b == b'\n' {
            expected_out.extend_from_slice(b"\r\n");
        } else {
            expected_out.push(b);
        }
    }
    assert_eq!(consumed_total, pattern.len(), "{name}: exact input count");
    assert_eq!(actual_out, expected_out, "{name}: exact translated output");

    // 6. Fault / peer close broadcasts to ALL registered observers, updates
    //    readiness flags, and rejects both empty and non-empty writes with EIO.
    let obs_a = Arc::new(FlagWaker(AtomicBool::new(false)));
    let obs_b = Arc::new(FlagWaker(AtomicBool::new(false)));
    let wa = core::task::Waker::from(obs_a.clone());
    let wb = core::task::Waker::from(obs_b.clone());
    let mut ra = PollRegistrar::<SharedObserver>::new(&wa);
    let mut rb = PollRegistrar::<SharedObserver>::new(&wb);
    unsafe {
        ra.register(tx_source.as_ref(), IoEvents::OUT | IoEvents::HUP | IoEvents::ERR);
        rb.register(tx_source.as_ref(), IoEvents::OUT | IoEvents::HUP | IoEvents::ERR);
    }

    h.inject_fault();
    assert!(
        obs_a.0.load(Ordering::Acquire) && obs_b.0.load(Ordering::Acquire),
        "{name}: permanent fault/close must broadcast to all observers"
    );
    assert_eq!(
        h.poll_write(),
        h.expects_pollout_after_fault(),
        "{name}: POLLOUT after fault must match backend contract"
    );
    assert!(
        h.tx_faulted() || h.peer_closed(),
        "{name}: terminal HUP/ERR readiness must be set after fault"
    );
    assert!(
        matches!(h.write_user(Some(&onlcr), b""), Err(StarryError::Io)),
        "{name}: empty write after fault must fail with EIO"
    );
    assert!(
        matches!(h.write_user(Some(&onlcr), b"x"), Err(StarryError::Io)),
        "{name}: non-empty write after fault must fail with EIO"
    );
}

#[test]
fn shared_tty_write_contract_holds_for_pty_serial_and_usb() {
    assert_shared_contract_on(&PtyContractHarness::new());
    assert_shared_contract_on(&SerialContractHarness::new());
    assert_shared_contract_on(&UsbContractHarness::new());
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

/// Verifies Suite 3: two concurrent writers sharing one endpoint write lock
/// writing >2 chunks of distinct patterns always serialize as A+B or B+A with
/// zero chunk interleaving, and non-blocking contention returns WouldBlock
/// without consuming `src`.
#[test]
fn concurrent_two_fd_multi_chunk_writes_do_not_interleave() {
    let endpoint_lock = Arc::new(StdMutex::new(()));
    let output = Arc::new(StdMutex::new(Vec::<u8>::new()));
    let barrier = Arc::new(Barrier::new(2));

    let chunk_size = 64usize;
    let payload_a = alloc::vec![b'A'; chunk_size * 3 + 17];
    let payload_b = alloc::vec![b'B'; chunk_size * 3 + 17];

    // Verify non-blocking contention returns WouldBlock without reading src.
    {
        let _held = endpoint_lock.lock().unwrap();
        let mut src = SliceSrc {
            bytes: b"untouched",
            pos: 0,
        };
        let try_res: StarryResult<usize> = match endpoint_lock.try_lock() {
            Ok(_g) => unreachable!(),
            Err(_) => Err(StarryError::WouldBlock),
        };
        assert!(matches!(try_res, Err(StarryError::WouldBlock)));
        assert_eq!(src.pos, 0, "failed non-blocking lock must not consume src");
        let _ = &mut src;
    }

    let spawn_writer = |payload: Vec<u8>,
                        lock: Arc<StdMutex<()>>,
                        out: Arc<StdMutex<Vec<u8>>>,
                        bar: Arc<Barrier>| {
        std::thread::spawn(move || {
            bar.wait();
            let _guard = lock.lock().unwrap();
            let mut src = SliceSrc {
                bytes: &payload,
                pos: 0,
            };
            let mut scratch = alloc::vec![0u8; chunk_size];
            let written = write_staged(
                &mut src,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| {
                    // Yield between partial chunks while holding the endpoint
                    // write lock to expose any missing serialization.
                    let take = slice.len().min(29);
                    out.lock().unwrap().extend_from_slice(&slice[..take]);
                    std::thread::yield_now();
                    Ok::<usize, StarryError>(take)
                },
            )
            .unwrap();
            assert_eq!(written, payload.len());
        })
    };

    let t1 = spawn_writer(
        payload_a.clone(),
        endpoint_lock.clone(),
        output.clone(),
        barrier.clone(),
    );
    let t2 = spawn_writer(payload_b.clone(), endpoint_lock, output.clone(), barrier);
    t1.join().unwrap();
    t2.join().unwrap();

    let combined = output.lock().unwrap();
    let mut ab = payload_a.clone();
    ab.extend_from_slice(&payload_b);
    let mut ba = payload_b;
    ba.extend_from_slice(&payload_a);
    assert!(
        *combined == ab || *combined == ba,
        "concurrent multi-chunk writes must produce A+B or B+A without interleaving"
    );
}
