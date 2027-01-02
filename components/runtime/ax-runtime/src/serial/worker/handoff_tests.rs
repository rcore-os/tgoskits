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
    rearm_calls: AtomicUsize,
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
        self.0.rearm_calls.fetch_add(1, Ordering::Relaxed);
        SerialEventSet::empty()
    }
}

#[test]
fn phantom_rx_backoff_defers_rearm_to_rearm_sources() {
    let (_runtime, mut worker, wire) = fixture();
    worker.phantom_rx_streak = PHANTOM_RX_BACKOFF_STREAK - 1;
    worker.pending_rearm = SerialEventSet::RX;
    let outcome = worker.service_rx(
        RxPath::Port,
        #[cfg(feature = "fault-injection")]
        false,
    );
    assert_eq!(outcome.served, 0);
    assert!(!outcome.blocked);
    assert_eq!(wire.rearm_calls.load(Ordering::Relaxed), 1);
    assert!(!worker.pending_rearm.contains(SerialEventSet::RX));

    worker.phantom_rx_streak = PHANTOM_RX_BACKOFF_STREAK;
    worker.pending_rearm = SerialEventSet::RX;
    let outcome = worker.service_rx(
        RxPath::Port,
        #[cfg(feature = "fault-injection")]
        false,
    );
    assert_eq!(outcome.served, 0);
    assert!(!outcome.blocked);
    assert_eq!(
        wire.rearm_calls.load(Ordering::Relaxed),
        1,
        "a backed-off receive pass must leave RX masked"
    );
    assert!(worker.pending_rearm.contains(SerialEventSet::RX));

    worker.rearm_sources();
    assert_eq!(wire.rearm_calls.load(Ordering::Relaxed), 2);
    assert!(!worker.pending_rearm.contains(SerialEventSet::RX));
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
        tty_output_lock: Mutex::new(()),
        log_barriers: AtomicUsize::new(0),
        lifecycle: RuntimeLifecycle::new(),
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
