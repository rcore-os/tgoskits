//! Deterministic handoff checks using the real worker and a backpressured UART.

use core::sync::atomic::AtomicUsize;
use std::collections::VecDeque;

use super::{
    super::{log_mailbox::LogRecordMeta, *},
    *,
};

#[derive(Default)]
struct Wire {
    room: AtomicUsize,
    bytes: std::sync::Mutex<Vec<u8>>,
    rx: std::sync::Mutex<VecDeque<RxSample>>,
    control_accesses: AtomicUsize,
}

struct Port(Arc<Wire>);
impl rdif_serial::UartPort for Port {
    fn startup(&mut self, _: &Config) -> Result<(), rdif_serial::ConfigError> {
        Ok(())
    }
    fn shutdown(&mut self) {
        self.0.control_accesses.fetch_add(1, Ordering::Relaxed);
    }
    fn set_config(&mut self, _: &Config) -> Result<(), rdif_serial::ConfigError> {
        Ok(())
    }
    fn read_rx(&mut self) -> Option<RxSample> {
        self.0.rx.lock().unwrap().pop_front()
    }
    fn discard_rx(&mut self) {}
    fn write_tx(&mut self, bytes: &[u8]) -> usize {
        let n = self.0.room.load(Ordering::Relaxed).min(bytes.len());
        self.0.room.fetch_sub(n, Ordering::Relaxed);
        self.0.bytes.lock().unwrap().extend_from_slice(&bytes[..n]);
        n
    }
    fn discard_tx(&mut self) -> bool {
        false
    }
    fn tx_idle(&mut self) -> bool {
        true
    }
    fn mask(&mut self, _: SerialEventSet) {}
    fn mask_all(&mut self) {
        self.0.control_accesses.fetch_add(1, Ordering::Relaxed);
    }
    fn rearm(&mut self, _: SerialEventSet) -> SerialEventSet {
        SerialEventSet::empty()
    }
}

#[test]
fn queued_irq_input_precedes_direct_port_input_across_backpressure() {
    let (runtime, mut worker, wire) = fixture();
    for mask in [IoEvents::empty(), IoEvents::IN] {
        assert!(runtime.poll_input(&mut Query::probe(mask)).is_empty());
    }
    let mut input = runtime.take_rx_subscription().unwrap();
    assert!(runtime.take_rx_subscription().is_none());
    let (producer, consumer) = spsc::channel(4);
    worker.irq_rx = consumer;
    let mut irq = RuntimeIrqPublisher {
        producer,
        bridge: runtime.shared.bridge.clone(),
        stats: runtime.shared.stats.clone(),
    };
    let sample = |byte| RxSample {
        byte: Some(byte),
        ..RxSample::default()
    };
    let mut report = rdif_serial::SerialIrqReport::default();
    report.rx.try_push(sample(b'v')).unwrap();
    irq.publish(report);
    wire.rx.lock().unwrap().extend(b"irtual".map(sample));

    // A port-read decision can precede an IRQ which consumes the first byte.
    // The actual worker must merge that older IRQ prefix before direct reads,
    // retaining the same order when the subscriber's ring fills mid-stream.
    let mut received = Vec::new();
    for _ in 0..2 {
        worker.service_rx(
            RxPath::Port,
            #[cfg(feature = "fault-injection")]
            false,
        );
        assert_eq!(
            runtime.poll_input(&mut Query::probe(IoEvents::IN)),
            IoEvents::IN
        );
        assert_eq!(input.readiness(), IoEvents::IN);
        let mut chunk = [RxItem::default(); 4];
        // This fixture drives both sides synchronously without a task runtime.
        // Exclusive ownership lets us drain the real ring without a task lock.
        let count = input.consumer.get_mut().as_mut().unwrap().drain(&mut chunk);
        for item in &chunk[..count] {
            match item {
                RxItem::Byte { byte, .. } => received.push(*byte),
                RxItem::Overrun => panic!("the bounded input must not overrun"),
            }
        }
    }
    assert_eq!(received, b"virtual");
    assert!(
        runtime
            .poll_input(&mut Query::probe(IoEvents::IN))
            .is_empty()
    );
    assert!(worker.pending_rx.is_none());
    assert!(worker.irq_rx.is_empty());
    assert!(wire.rx.lock().unwrap().is_empty());
}
struct Emergency;
impl rdif_serial::UartEmergencyTx for Emergency {
    unsafe fn mask_interrupts_unlocked(&self) {
        panic!("unexpected emergency access")
    }
    unsafe fn try_write_unlocked(&self, _: &[u8]) -> usize {
        panic!("unexpected emergency access")
    }
}

fn fixture() -> (SerialRuntimeHandle, SerialWorker, Arc<Wire>) {
    let wire = Arc::new(Wire::default());
    let mailbox = Arc::new(LogMailbox::new(1));
    assert!(mailbox.claim(0));
    let (_, irq_rx) = spsc::channel(4);
    let (rx_output, rx_input) = spsc::channel(4);
    let shared = Arc::new(RuntimeShared {
        index: 0,
        info: SerialDeviceInfo {
            name: "probe".into(),
            device_id: rdrive::DeviceId::new(),
            firmware_path: "probe".into(),
            alias_index: None,
            paddr: 0x1000,
            address: rdif_serial::SerialAddress::Mmio(0x1000),
            initial_baudrate: 115200,
            irq: None,
        },
        owner_cpu: 0,
        #[cfg(feature = "fault-injection")]
        deferred_test_consumed: AtomicU8::new(0),
        polling: false,
        port: RawSpinLock::new(Box::new(Port(wire.clone()))),
        register_gate: Arc::new(UartRegisterGate::new(Emergency)),
        ingress: TxIngress::new(),
        log_mailbox: mailbox,
        rx_observer: rx_input.observer(),
        rx_subscription: RawSpinLock::new(Some(rx_input)),
        log_subscription_gate: RawSpinLock::new(OrderedOutput::new(8)),
        log_subscription_active: AtomicBool::new(false),
        log_subscription_dropped_records: AtomicUsize::new(0),
        log_subscription_dropped_bytes: AtomicUsize::new(0),
        control: ControlQueue::new(),
        bridge: Arc::new(RuntimeIrqBridge::new()),
        stats: Arc::new(SerialStatsAtomic::new()),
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
        irq_disable_busy: AtomicBool::new(false),
    });
    shared.set_started(true);
    shared.ingress.start_accepting();
    let worker = SerialWorker::new(shared.clone(), irq_rx, rx_output);
    (SerialRuntimeHandle { shared }, worker, wire)
}

#[test]
fn pending_log_precedes_new_output_after_subscription_handoff() {
    for initial_room in [0, 3] {
        let (runtime, mut worker, wire) = fixture();
        let meta = LogRecordMeta::print(0, None);
        assert!(
            runtime
                .shared
                .publish_log(0, meta, format_args!("old-record\n"))
                .published()
        );
        wire.room.store(initial_room, Ordering::Relaxed);
        assert!(worker.service_tx().blocked);
        assert!(worker.pending_log.is_some());
        assert_eq!(wire.bytes.lock().unwrap().len(), initial_room);
        assert!(
            runtime
                .shared
                .publish_log(0, meta, format_args!("mailbox-record\n"))
                .published()
        );
        let subscription = runtime.take_log_subscription().unwrap();
        assert!(
            runtime
                .shared
                .publish_log(0, meta, format_args!("new-log\n"))
                .published()
        );
        subscription.write_output(1, b"guest-bytes\n").unwrap();
        // Exercise the actual ingress used by the physical output task.
        let sender = SerialTxSender {
            shared: runtime.shared.clone(),
        };
        while let Some(record) = subscription.try_read() {
            assert_eq!(
                sender.try_write(record.bytes()).unwrap(),
                record.bytes().len()
            );
        }
        assert_eq!(sender.try_write(b"host-bytes\n").unwrap(), 11);
        assert!(worker.service_tx().blocked);
        assert_eq!(wire.bytes.lock().unwrap().len(), initial_room);
        wire.room.store(4096, Ordering::Relaxed);
        let expected = b"old-record\r\nmailbox-record\r\nnew-log\r\nguest-bytes\nhost-bytes\n";
        while wire.bytes.lock().unwrap().len() < expected.len() {
            let before = wire.bytes.lock().unwrap().len();
            assert!(!worker.service_tx().blocked);
            assert!(
                wire.bytes.lock().unwrap().len() > before,
                "UART must make progress"
            );
        }
        let sent = wire.bytes.lock().unwrap();
        assert_eq!(
            sent.as_slice(),
            expected,
            "initial UART write room: {initial_room}"
        );
    }
}

#[test]
fn console_event_wait_rejects_stopped_and_foreign_subscriptions() {
    let (runtime, _worker, _wire) = fixture();
    let input = runtime.take_rx_subscription().unwrap();
    let logs = runtime.take_log_subscription().unwrap();
    let (other, _other_worker, _other_wire) = fixture();
    let foreign_logs = other.take_log_subscription().unwrap();
    assert_eq!(
        input.wait_console_event_until(Some(&foreign_logs), || false),
        Err(RuntimeError::OperationNotSupported),
    );
    runtime.shared.set_started(false);
    assert_eq!(
        input.wait_console_event_until(Some(&logs), || false),
        Err(RuntimeError::SerialNotStarted),
    );
    assert_eq!(
        logs.wait_readable_until(|| false),
        Err(RuntimeError::SerialNotStarted),
    );
}

#[test]
fn drain_reports_transmission_or_shutdown_to_the_submitter() {
    for stop in [false, true] {
        let (runtime, mut worker, wire) = fixture();
        let sender = SerialTxSender {
            shared: runtime.shared.clone(),
        };
        assert_eq!(sender.try_write(b"queued"), Ok(6));
        let result = runtime.shared.control.submit_drain(|| {
            worker.process_control_commands();
            worker.progress_tx_drain();
            assert!(worker.pending_drain.is_some());
            if stop {
                worker.shutdown_port().unwrap();
            } else {
                wire.room.store(6, Ordering::Relaxed);
                worker.service_tx();
            }
            worker.progress_tx_drain();
        });
        if stop {
            assert_eq!(result, Err(RuntimeError::SerialNotStarted));
            assert!(wire.bytes.lock().unwrap().is_empty());
        } else {
            assert_eq!(result, Ok(()));
            assert_eq!(*wire.bytes.lock().unwrap(), b"queued");
        }
    }
}

#[test]
fn shutdown_only_accesses_a_started_uart() {
    let (runtime, mut worker, wire) = fixture();
    runtime.shared.set_started(false);
    worker.shutdown_port().unwrap();
    assert_eq!(worker.discard_rx(), Err(RuntimeError::SerialNotStarted));
    assert_eq!(worker.discard_tx(), Err(RuntimeError::SerialNotStarted));
    assert_eq!(wire.control_accesses.load(Ordering::Relaxed), 0);

    runtime.shared.set_started(true);
    let meta = LogRecordMeta::print(0, None);
    assert!(
        runtime
            .shared
            .publish_log(0, meta, format_args!("queued before stop"))
            .published()
    );
    let shutdown = |worker: &mut SerialWorker| {
        runtime.shared.control.submit(ControlOp::Shutdown, || {
            worker.process_control_commands();
        })
    };
    // A concurrent route change prevents disable even though the UART
    // itself can stop. Retrying must not touch the dormant hardware.
    runtime
        .shared
        .irq_disable_busy
        .store(true, Ordering::Relaxed);
    for _ in 0..2 {
        assert_eq!(
            shutdown(&mut worker),
            Err(RuntimeError::Irq(ax_irq::IrqError::Busy))
        );
        assert!(!runtime.shared.started());
        assert_eq!(wire.control_accesses.load(Ordering::Relaxed), 2);
        assert!(!worker.logs_serviceable());
    }
    assert_eq!(
        worker.start_port(PortStart::Configure(&Config::new())),
        Err(RuntimeError::Irq(ax_irq::IrqError::Busy))
    );
    assert!(!runtime.shared.started());
    assert_eq!(wire.control_accesses.load(Ordering::Relaxed), 2);
    runtime
        .shared
        .irq_disable_busy
        .store(false, Ordering::Relaxed);
    shutdown(&mut worker).unwrap();
    assert_eq!(wire.control_accesses.load(Ordering::Relaxed), 2);

    worker
        .start_port(PortStart::Configure(&Config::new()))
        .unwrap();
    wire.room.store(64, Ordering::Relaxed);
    assert!(!worker.service_tx().blocked);
    assert_eq!(*wire.bytes.lock().unwrap(), b"queued before stop");
}

#[test]
fn restart_replaces_the_recorded_startup_baudrate() {
    let (runtime, mut worker, _) = fixture();
    for baudrate in [Some(115_200), Some(230_400), None] {
        worker.shutdown_port().unwrap();
        let mut config = Config::new();
        if let Some(baudrate) = baudrate {
            config = config.baudrate(baudrate);
        }
        worker.start_port(PortStart::Configure(&config)).unwrap();
        assert_eq!(runtime.startup_baudrate().map(NonZeroU32::get), baudrate);
    }
}

struct FlagWaker(AtomicBool);

impl alloc::task::Wake for FlagWaker {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn task_output_tx_window_full_queue_irq_drain_and_wakes() {
    use axpoll::{IoEvents, Role};

    let (runtime, mut worker, wire) = fixture();
    let output = runtime.task_output();
    let tx_source = output.poll_source();

    // Fill all 16 frames of TxIngress through try_with_tx_window.
    let mut submitted_bytes = 0usize;
    while output.write_room() > 0 {
        let written = output
            .try_with_tx_window(|win| {
                let n = win.room().min(ingress::TX_FRAME_BYTES);
                let chunk = alloc::vec![b'S'; n];
                win.append_exact(&chunk);
                n
            })
            .unwrap();
        assert!(written > 0);
        submitted_bytes += written;
    }
    assert_eq!(output.write_room(), 0);

    // Full queue exposes room == 0 (caller maps to WouldBlock) while an empty
    // probe still succeeds without waiting.
    assert_eq!(output.try_with_tx_window(|win| win.room()), Ok(0));

    // Register a TX observer before the worker pops one frame on TX_SPACE IRQ.
    let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Arc::new(core::task::Waker::from(flag.clone()));
    let _sub = tx_source
        .subscribe(IoEvents::OUT, Role::Shared, waker)
        .unwrap();
    assert!(!flag.0.load(Ordering::Acquire));

    wire.room.store(64, Ordering::Relaxed);
    worker.service_tx();
    assert!(
        flag.0.load(Ordering::Acquire),
        "popping a TX frame must wake tx_source"
    );
    assert!(output.write_room() >= ingress::TX_FRAME_BYTES);

    // Atomic CRLF submission succeeds without splitting across partial frames.
    let crlf_written = output
        .try_with_tx_window(|win| {
            assert!(win.room() >= 2);
            win.append_exact(b"\r\n");
            2
        })
        .unwrap();
    assert_eq!(crlf_written, 2);

    // Drain everything through the worker and verify exact wire bytes.
    wire.room.store(submitted_bytes + 64, Ordering::Relaxed);
    while wire.bytes.lock().unwrap().len() < submitted_bytes + 2 {
        worker.service_tx();
    }
    let bytes = wire.bytes.lock().unwrap();
    assert_eq!(bytes.len(), submitted_bytes + 2);
    assert!(bytes[..submitted_bytes].iter().all(|&b| b == b'S'));
    assert_eq!(&bytes[submitted_bytes..], b"\r\n");
}

#[test]
fn task_output_shared_console_wait_idle_and_reconfigure_serialize_and_wake() {
    use axpoll::{IoEvents, Role};

    let (runtime, mut worker, wire) = fixture();
    let output = runtime.task_output();
    let tx_source = output.poll_source();

    // Shared console write_fmt and TTY try_with_tx_window share tty_output_lock
    // and preserve strict FIFO order on the wire.
    output.write_fmt(format_args!("console\n")).unwrap();
    output
        .try_with_tx_window(|win| win.append_exact(b"tty-tail"))
        .unwrap();

    // Holding tty_output_lock (as shared console or reconfigure does) makes
    // write_room() == 0, exposes room == 0 to try_with_tx_window, and arms a
    // wake on lock release.
    let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Arc::new(core::task::Waker::from(flag.clone()));
    let _sub = tx_source
        .subscribe(IoEvents::OUT, Role::Shared, waker)
        .unwrap();

    let held = output.lock_tty_output();
    assert_eq!(output.write_room(), 0);
    assert_eq!(output.try_with_tx_window(|win| win.room()), Ok(0));
    assert!(!flag.0.load(Ordering::Acquire));
    drop(held);
    assert!(
        flag.0.load(Ordering::Acquire),
        "releasing tty_output_lock must wake contended TX waiters"
    );

    // Exercise wait_idle (drain barrier) + SetConfig + reconfigure publish order
    // deterministically with the real worker without parking in ax-task.
    wire.room.store(1024, Ordering::Relaxed);
    {
        let _output_guard = output.lock_tty_output();
        let _barrier = SerialOutputBarrier::new(runtime.shared.clone());
        runtime
            .shared
            .control
            .submit_drain(|| {
                worker.process_control_commands();
                worker.service_tx();
                worker.progress_tx_drain();
            })
            .unwrap();
        runtime
            .shared
            .control
            .submit(
                ControlOp::SetConfig(Config::new().baudrate(230_400)),
                || {
                    worker.process_control_commands();
                },
            )
            .unwrap();
    }
    assert_eq!(*wire.bytes.lock().unwrap(), b"console\r\ntty-tail");

    // Verify `SerialTaskOutput::reconfigure` publishes under `tty_output_lock`
    // and wakes TX observers upon releasing the lock.
    let flag2 = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker2 = Arc::new(core::task::Waker::from(flag2.clone()));
    let _sub2 = tx_source
        .subscribe(IoEvents::OUT, Role::Shared, waker2)
        .unwrap();

    let published = AtomicBool::new(false);
    output
        .reconfigure(None, false, || {
            assert_eq!(output.write_room(), 0);
            published.store(true, Ordering::Release);
        })
        .unwrap();
    assert!(published.load(Ordering::Acquire));
    assert!(flag2.0.load(Ordering::Acquire));
    assert!(output.write_room() > 0);
}

#[test]
fn task_output_fault_broadcasts_all_waiters_and_rejects_empty_probe() {
    use axpoll::{IoEvents, Role};

    let (runtime, mut worker, _wire) = fixture();
    let output = runtime.task_output();
    let tx_source = output.poll_source();

    let w1 = Arc::new(FlagWaker(AtomicBool::new(false)));
    let w2 = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker1 = Arc::new(core::task::Waker::from(w1.clone()));
    let waker2 = Arc::new(core::task::Waker::from(w2.clone()));
    let _sub1 = tx_source
        .subscribe(
            IoEvents::OUT | IoEvents::ERR | IoEvents::HUP,
            Role::Shared,
            waker1,
        )
        .unwrap();
    let _sub2 = tx_source
        .subscribe(
            IoEvents::OUT | IoEvents::ERR | IoEvents::HUP,
            Role::Shared,
            waker2,
        )
        .unwrap();

    assert!(!output.is_faulted());
    assert!(output.write_room() > 0);

    worker.stop_faulted_port();

    assert!(output.is_faulted());
    assert_eq!(output.write_room(), 0);
    assert!(w1.0.load(Ordering::Acquire));
    assert!(w2.0.load(Ordering::Acquire));
    assert_eq!(
        output.try_with_tx_window(|_| ()),
        Err(RuntimeError::ConsoleFailedClosed)
    );
}

#[test]
fn task_output_tx_window_unstarted_and_racing_ingress_exhaustion() {
    let (handle, mut worker, wire) = fixture();
    let output = handle.task_output();
    let shared = &handle.shared;

    // Unstarted port rejects window access with SerialNotStarted.
    shared.set_started(false);
    assert_eq!(output.write_room(), 0);
    assert_eq!(
        output.try_with_tx_window(|w| w.room()),
        Err(RuntimeError::SerialNotStarted)
    );

    // Started port exposes a bounded window and commits appended bytes atomically
    // onto the real worker/wire path.
    shared.set_started(true);
    assert!(output.write_room() >= SERIAL_TX_WINDOW_BYTES);
    let committed = output
        .try_with_tx_window(|win| {
            assert_eq!(win.room(), SERIAL_TX_WINDOW_BYTES);
            win.append_exact(b"uart-window");
            assert_eq!(win.room(), SERIAL_TX_WINDOW_BYTES - 11);
            11usize
        })
        .unwrap();
    assert_eq!(committed, 11);
    assert!(shared.bridge.worker_signal.is_pending());
    wire.room.store(64, Ordering::Relaxed);
    worker.service_tx();
    assert_eq!(*wire.bytes.lock().unwrap(), b"uart-window");
    wire.bytes.lock().unwrap().clear();

    // If concurrent submissions exhaust the ingress ring while the window is
    // open, committing the buffered window returns WouldBlock with no partial
    // frames published onto the wire.
    let mut filler_bytes = 0usize;
    let err = output
        .try_with_tx_window(|win| {
            win.append_exact(b"racing");
            while shared.ingress.try_write(b"x", || {}) > 0 {
                filler_bytes += 1;
            }
        })
        .unwrap_err();
    assert_eq!(err, RuntimeError::WouldBlock);
    assert!(filler_bytes > 0);
    wire.room.store(filler_bytes + 64, Ordering::Relaxed);
    while wire.bytes.lock().unwrap().len() < filler_bytes {
        worker.service_tx();
    }
    worker.service_tx();
    let drained = wire.bytes.lock().unwrap();
    assert_eq!(drained.len(), filler_bytes);
    assert!(drained.iter().all(|&b| b == b'x'));
}

#[test]
fn task_output_try_lock_contention_arms_wakeup_on_release() {
    use axpoll::{IoEvents, Role};

    let (handle, _worker, _wire) = fixture();
    let output = handle.task_output();
    let source = output.poll_source();

    // Contending against `try_lock_tty_output` (where `always_wake = false`)
    // sets `tty_output_contended`, reports zero room, and wakes OUT on drop.
    let try_guard = output.try_lock_tty_output().expect("unlocked initially");
    assert_eq!(output.write_room(), 0);
    let obs = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Arc::new(core::task::Waker::from(obs.clone()));
    let _sub = source
        .subscribe(IoEvents::OUT, Role::Shared, waker)
        .unwrap();

    let room_while_contended = output.try_with_tx_window(|win| win.room()).unwrap();
    assert_eq!(room_while_contended, 0);
    assert_eq!(output.try_write(b"x"), Err(RuntimeError::WouldBlock));
    assert!(
        !obs.0.load(Ordering::Acquire),
        "waker must not fire before output lock drops"
    );

    drop(try_guard);
    assert!(
        obs.0.load(Ordering::Acquire),
        "releasing contended tty_output_lock must wake OUT observers"
    );
    assert!(output.write_room() > 0);
}

#[test]
fn task_output_write_room_only_poll_arms_wakeup_on_release() {
    use axpoll::{IoEvents, Query, Readiness, Role, Subscriptions};

    let (handle, _worker, _wire) = fixture();
    let output = handle.task_output();
    let source = output.poll_source();

    assert!(output.write_room() > 0);

    // Path 1: direct `write_room()` query after subscribing to `tx_source`.
    let try_guard = output.try_lock_tty_output().expect("unlocked initially");
    let obs = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Arc::new(core::task::Waker::from(obs.clone()));
    let _sub = source
        .subscribe(IoEvents::OUT, Role::Shared, waker)
        .unwrap();

    assert_eq!(output.write_room(), 0);
    assert!(
        !obs.0.load(Ordering::Acquire),
        "waker must not fire before output lock drops"
    );

    drop(try_guard);
    assert!(
        obs.0.load(Ordering::Acquire),
        "releasing tty_output_lock must wake pure POLLOUT observers"
    );
    assert!(output.write_room() > 0);

    // Path 2: register and query strictly through `Readiness::poll_ready`
    // without calling `write_room` or `try_write` while the lock is held.
    let try_guard = output.try_lock_tty_output().expect("unlocked initially");
    let poll_obs = Arc::new(FlagWaker(AtomicBool::new(false)));
    let poll_waker = Arc::new(core::task::Waker::from(poll_obs.clone()));
    let mut subs = Subscriptions::default();
    let mut query = Query::observe(IoEvents::OUT, Role::Shared, false, poll_waker, &mut subs);
    let events = output.poll_ready(&mut query);
    assert!(query.finish().is_ok());
    assert!(
        !events.contains(IoEvents::OUT),
        "poll_ready must not report OUT while tty_output_lock is held"
    );
    assert!(
        !poll_obs.0.load(Ordering::Acquire),
        "waker must not fire before output lock drops"
    );

    drop(try_guard);
    assert!(
        poll_obs.0.load(Ordering::Acquire),
        "releasing tty_output_lock must wake pure poll_ready observers"
    );
    let mut probe = Query::probe(IoEvents::OUT);
    assert!(output.poll_ready(&mut probe).contains(IoEvents::OUT));
}
