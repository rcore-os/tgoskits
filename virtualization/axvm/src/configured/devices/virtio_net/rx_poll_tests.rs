//! Deterministic RX poll interrupt-coalescing tests.

use std::sync::Weak;

use axdevice::{AccessWidth, DeviceManagerError, DeviceManagerResult};
use axdevice_base::{
    ControllerInputId, DeviceId, DeviceVcpuId, InterruptControllerId, InterruptEndpoint, IrqError,
    IrqResult, WiredIrqInput, WiredIrqSink,
};
use axvirtio_common::constants as vc;
use axvirtio_net::{AXVIRTIO_NET_FEATURES, VIRTIO_NET_HDR_MODERN_SIZE};

use super::*;

static NEXT_PORT: AtomicUsize = AtomicUsize::new(1);

const MMIO_BASE: u64 = 0x1000_0000;
// Keep enough RX buffers for a continuous burst larger than the removed
// third-round 64-frame poll cap.
const QUEUE_SIZE: u16 = 128;
const DESC_BASE: usize = 0x4000;
const AVAIL_BASE: usize = 0x4800;
const USED_BASE: usize = 0x4a00;
const RING_END: usize = 0x4f00;
const BUFFER_BASE: usize = 0x1_0000;
const BUFFER_STRIDE: usize = 0x100;
const BUFFER_LEN: u32 = 128;
const FRAME_LEN: usize = 64;
const PREVIOUS_RX_POLL_BUDGET: usize = 64;
const MEM_LEN: usize = BUFFER_BASE + QUEUE_SIZE as usize * BUFFER_STRIDE;

struct TestWakeTarget {
    fail: AtomicBool,
    ingress_lock_free: AtomicBool,
    endpoint: Mutex<Option<Weak<PortEndpoint>>>,
}

impl TestWakeTarget {
    fn new() -> Self {
        Self {
            fail: AtomicBool::new(false),
            ingress_lock_free: AtomicBool::new(false),
            endpoint: Mutex::new(None),
        }
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::Release);
    }
}

impl WakeTarget for TestWakeTarget {
    fn notify(&self) -> Result<(), crate::runtime::queue::SignalError> {
        let endpoint = {
            let slot = self.endpoint.lock().expect("wake endpoint slot poisoned");
            slot.as_ref().and_then(Weak::upgrade)
        };
        if let Some(endpoint) = endpoint
            && endpoint.try_lock_ingress().is_ok()
        {
            self.ingress_lock_free.store(true, Ordering::Release);
        }
        if self.fail.load(Ordering::Acquire) {
            Err(crate::runtime::queue::SignalError::Closed)
        } else {
            Ok(())
        }
    }
}

struct TestIrqSink {
    attempts: AtomicUsize,
    failures: AtomicUsize,
    fail: AtomicBool,
    ingress_lock_free: AtomicBool,
    endpoint: Mutex<Option<Weak<PortEndpoint>>>,
}

impl TestIrqSink {
    fn new() -> Self {
        Self {
            attempts: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            ingress_lock_free: AtomicBool::new(true),
            endpoint: Mutex::new(None),
        }
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::Release);
    }
}

impl WiredIrqSink for TestIrqSink {
    fn set_level(&self, _input: ControllerInputId, _asserted: bool) -> IrqResult {
        Ok(())
    }

    fn pulse(&self, _input: ControllerInputId) -> IrqResult {
        let endpoint = {
            let slot = self.endpoint.lock().expect("irq endpoint slot poisoned");
            slot.as_ref().and_then(Weak::upgrade)
        };
        if let Some(endpoint) = endpoint
            && endpoint.try_lock_ingress().is_err()
        {
            self.ingress_lock_free.store(false, Ordering::Release);
        }

        self.attempts.fetch_add(1, Ordering::AcqRel);
        if self.fail.load(Ordering::Acquire) {
            self.failures.fetch_add(1, Ordering::AcqRel);
            return Err(IrqError::Backend {
                endpoint: InterruptEndpoint::Wired {
                    controller: InterruptControllerId::new(0),
                    input: ControllerInputId::new(0),
                },
                operation: "pulse",
                detail: "injected RX IRQ failure".into(),
            });
        }
        Ok(())
    }
}

struct Injection {
    endpoint: Arc<PortEndpoint>,
    remaining: usize,
    byte: u8,
}

struct TestMemory {
    bytes: Vec<u8>,
    injection: Option<Injection>,
}

impl TestMemory {
    fn new() -> Self {
        Self {
            bytes: std::vec![0; MEM_LEN],
            injection: None,
        }
    }

    fn put(&mut self, offset: usize, bytes: &[u8]) {
        let end = offset
            .checked_add(bytes.len())
            .expect("test guest memory offset overflow");
        self.bytes[offset..end].copy_from_slice(bytes);
    }

    fn read_u16(&self, offset: usize) -> u16 {
        u16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes([
            self.bytes[offset],
            self.bytes[offset + 1],
            self.bytes[offset + 2],
            self.bytes[offset + 3],
        ])
    }
}

impl DeviceContext for TestMemory {
    fn device_id(&self) -> DeviceId {
        DeviceId::new(0)
    }

    fn read_guest_memory(
        &mut self,
        _grant: &DmaGrant,
        addr: GuestPhysAddr,
        data: &mut [u8],
    ) -> Result<(), DeviceError> {
        let start = addr.as_usize();
        let end = start.checked_add(data.len()).ok_or(DeviceError::NotFound)?;
        data.copy_from_slice(self.bytes.get(start..end).ok_or(DeviceError::NotFound)?);
        Ok(())
    }

    fn write_guest_memory(
        &mut self,
        _grant: &DmaGrant,
        addr: GuestPhysAddr,
        data: &[u8],
    ) -> Result<(), DeviceError> {
        let start = addr.as_usize();
        let end = start.checked_add(data.len()).ok_or(DeviceError::NotFound)?;
        self.bytes
            .get_mut(start..end)
            .ok_or(DeviceError::NotFound)?
            .copy_from_slice(data);

        // RX payload writes are longer than the 8-byte used-element update.
        if data.len() > 8
            && let Some(injection) = self.injection.as_mut()
            && injection.remaining != 0
        {
            let frame = std::vec![injection.byte; FRAME_LEN];
            assert!(
                injection.endpoint.deliver_ingress(&frame),
                "continuous RX injection must fit ingress"
            );
            injection.remaining -= 1;
        }
        Ok(())
    }
}

struct RxHarness {
    runtime: Arc<VirtioNetRuntimeDevice>,
    endpoint: Arc<PortEndpoint>,
    sink: Arc<TestIrqSink>,
    wake: Arc<TestWakeTarget>,
    memory: TestMemory,
    grant: DmaGrant,
}

impl RxHarness {
    fn new(available_buffers: usize) -> Self {
        let id = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
        let port_id = SwitchPortId::new(id, 0, 0);
        let mac = [
            0x02,
            0x7e,
            (id >> 16) as u8,
            (id >> 8) as u8,
            id as u8,
            0x01,
        ];
        let mac_reservation = reserve_guest_mac(mac).expect("reserve test guest MAC");

        let switch = VirtualSwitch::new();
        let wake = Arc::new(TestWakeTarget::new());
        let endpoint = PortEndpoint::new(
            port_id,
            mac,
            switch.clone(),
            Some(stats::PortCounters::allocate(None, port_id, 0, mac)),
            wake.clone(),
        );
        endpoint.activate();
        *wake.endpoint.lock().expect("wake endpoint slot poisoned") =
            Some(Arc::downgrade(&endpoint));

        let sink = Arc::new(TestIrqSink::new());
        *sink.endpoint.lock().expect("irq endpoint slot poisoned") =
            Some(Arc::downgrade(&endpoint));
        let irq = WiredIrqInput::new(
            InterruptControllerId::new(0),
            ControllerInputId::new(0),
            InterruptTrigger::EdgeTriggered,
            sink.clone(),
        )
        .connect()
        .expect("connect test RX IRQ");

        let registration = switch
            .register_owned(endpoint.clone())
            .expect("register test RX port");
        let model = Arc::new(
            VirtioMmioNetDevice::new(
                GuestPhysAddr::from(MMIO_BASE as usize),
                MMIO_SIZE as usize,
                SwitchBackend {
                    endpoint: endpoint.clone(),
                    switch,
                },
                VirtioNetConfig::new(mac),
                NoGuestMemoryAccessor,
            )
            .expect("construct test virtio-net device"),
        );
        let grant = DmaGrant::new();
        let runtime = Arc::new(VirtioNetRuntimeDevice {
            model,
            irq,
            grant: grant.clone(),
            endpoint: endpoint.clone(),
            mmio_base: MMIO_BASE,
            _registration: registration,
            _mac_reservation: mac_reservation,
            _stats_registration: None,
            resources: Vec::<Resource>::new().into_boxed_slice(),
        });
        let mut harness = Self {
            runtime,
            endpoint,
            sink,
            wake,
            memory: TestMemory::new(),
            grant,
        };
        harness.configure_rx(available_buffers);
        harness
    }

    fn configure_rx(&mut self, available_buffers: usize) {
        assert!(available_buffers <= QUEUE_SIZE as usize);
        self.memory.bytes[DESC_BASE..RING_END].fill(0);
        for slot in 0..QUEUE_SIZE as usize {
            let addr = (BUFFER_BASE + slot * BUFFER_STRIDE) as u64;
            let mut desc = [0u8; 16];
            desc[0..8].copy_from_slice(&addr.to_le_bytes());
            desc[8..12].copy_from_slice(&BUFFER_LEN.to_le_bytes());
            desc[12..14].copy_from_slice(&vc::VIRTQ_DESC_F_WRITE.to_le_bytes());
            self.memory.put(DESC_BASE + slot * 16, &desc);
        }
        self.publish_rx_buffers(0, available_buffers);

        let features = AXVIRTIO_NET_FEATURES;
        let ready_status = vc::VIRTIO_STATUS_ACKNOWLEDGE
            | vc::VIRTIO_STATUS_DRIVER
            | vc::VIRTIO_STATUS_FEATURES_OK;
        self.write_reg(vc::VIRTIO_MMIO_DRIVER_FEATURES_SEL, 0);
        self.write_reg(vc::VIRTIO_MMIO_DRIVER_FEATURES, features as u32);
        self.write_reg(vc::VIRTIO_MMIO_DRIVER_FEATURES_SEL, 1);
        self.write_reg(vc::VIRTIO_MMIO_DRIVER_FEATURES, (features >> 32) as u32);
        self.write_reg(vc::VIRTIO_MMIO_STATUS, ready_status);
        for (reg, value) in [
            (vc::VIRTIO_MMIO_QUEUE_SEL, u32::from(RX_QUEUE_INDEX)),
            (vc::VIRTIO_MMIO_QUEUE_NUM, u32::from(QUEUE_SIZE)),
            (vc::VIRTIO_MMIO_QUEUE_DESC_LOW, DESC_BASE as u32),
            (vc::VIRTIO_MMIO_QUEUE_DESC_HIGH, (DESC_BASE >> 32) as u32),
            (vc::VIRTIO_MMIO_QUEUE_AVAIL_LOW, AVAIL_BASE as u32),
            (vc::VIRTIO_MMIO_QUEUE_AVAIL_HIGH, (AVAIL_BASE >> 32) as u32),
            (vc::VIRTIO_MMIO_QUEUE_USED_LOW, USED_BASE as u32),
            (vc::VIRTIO_MMIO_QUEUE_USED_HIGH, (USED_BASE >> 32) as u32),
            (vc::VIRTIO_MMIO_QUEUE_READY, 1),
        ] {
            self.write_reg(reg, value);
        }
        self.write_reg(
            vc::VIRTIO_MMIO_STATUS,
            ready_status | vc::VIRTIO_STATUS_DRIVER_OK,
        );
    }

    fn publish_rx_buffers(&mut self, first_slot: usize, count: usize) {
        assert!(first_slot + count <= QUEUE_SIZE as usize);
        for slot in first_slot..first_slot + count {
            self.memory
                .put(AVAIL_BASE + 4 + slot * 2, &(slot as u16).to_le_bytes());
        }
        self.memory
            .put(AVAIL_BASE + 2, &((first_slot + count) as u16).to_le_bytes());
    }

    fn write_reg(&mut self, reg: usize, value: u32) {
        let access = DeviceAccess::new(
            DeviceVcpuId::new(0),
            BusKind::Mmio,
            MMIO_BASE + reg as u64,
            AccessWidth::Dword,
        );
        self.runtime
            .write(&access, u64::from(value), &mut self.memory)
            .expect("test MMIO write succeeds");
    }

    fn read_reg(&mut self, reg: usize) -> u32 {
        let access = DeviceAccess::new(
            DeviceVcpuId::new(0),
            BusKind::Mmio,
            MMIO_BASE + reg as u64,
            AccessWidth::Dword,
        );
        self.runtime
            .read(&access, &mut self.memory)
            .expect("test MMIO read succeeds") as u32
    }

    fn enqueue(&self, byte: u8) {
        let frame = std::vec![byte; FRAME_LEN];
        assert!(self.endpoint.deliver_ingress(&frame));
    }

    fn inject_after_payload(&mut self, remaining: usize, byte: u8) {
        self.memory.injection = Some(Injection {
            endpoint: self.endpoint.clone(),
            remaining,
            byte,
        });
    }

    fn poll(&mut self) -> DeviceManagerResult {
        self.runtime.poll_dma(0, &mut self.memory, &self.grant)
    }

    fn used_idx(&self) -> u16 {
        self.memory.read_u16(USED_BASE + 2)
    }

    fn used_elem(&self, index: usize) -> (u32, u32) {
        let offset = USED_BASE + 4 + index * 8;
        (
            self.memory.read_u32(offset),
            self.memory.read_u32(offset + 4),
        )
    }

    fn snapshot(&self) -> VirtioNetPortStats {
        self.endpoint
            .stats()
            .expect("test endpoint has diagnostics")
            .snapshot()
    }
}

fn assert_irq(harness: &RxHarness, requested: u64, pulses: u64, errors: u64) {
    let irq = harness.snapshot().irq;
    assert_eq!(irq.rx_requested, requested);
    assert_eq!(irq.rx_pulses, pulses);
    assert_eq!(irq.rx_errors, errors);
}

fn assert_used_prefix(harness: &RxHarness, count: usize) {
    assert_eq!(harness.used_idx(), count as u16);
    for index in 0..count {
        let (id, len) = harness.used_elem(index);
        assert_eq!(id, index as u32);
        assert_eq!(len, (VIRTIO_NET_HDR_MODERN_SIZE + FRAME_LEN) as u32);
    }
}

#[test]
fn rx_poll_flushes_tail_and_coalesces_batch_with_used_publication() {
    let mut harness = RxHarness::new(6);
    harness.enqueue(0xa1);
    harness.poll().expect("single RX poll");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 1);
    assert_eq!(harness.snapshot().rx.delivered.frames, 1);
    assert_used_prefix(&harness, 1);
    assert_irq(&harness, 1, 1, 0);

    for byte in 1..5u8 {
        harness.enqueue(byte);
    }
    harness.poll().expect("batched RX poll");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 2);
    assert_eq!(harness.snapshot().rx.delivered.frames, 5);
    assert_used_prefix(&harness, 5);
    assert_irq(&harness, 2, 2, 0);
    assert!(harness.sink.ingress_lock_free.load(Ordering::Acquire));
}

#[test]
fn rx_poll_flushes_finite_batches_under_continuous_inflow() {
    const TOTAL: usize = RX_IRQ_BATCH_FRAMES * 2 + 3;
    let mut harness = RxHarness::new(TOTAL);
    harness.enqueue(0x11);
    harness.inject_after_payload(TOTAL - 1, 0x5a);

    harness.poll().expect("continuous RX poll");

    let batches = TOTAL.div_ceil(RX_IRQ_BATCH_FRAMES);
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), batches);
    assert_eq!(harness.snapshot().rx.delivered.frames, TOTAL as u64);
    assert_used_prefix(&harness, TOTAL);
    assert_irq(&harness, batches as u64, batches as u64, 0);
    assert!(!harness.endpoint.has_pending_ingress());
    assert!(harness.sink.ingress_lock_free.load(Ordering::Acquire));
}

#[test]
fn rx_poll_drains_continuous_inflow_past_old_budget_without_self_wake() {
    const EXTRA_FRAMES: usize = 8;
    const TOTAL_FRAMES: usize = PREVIOUS_RX_POLL_BUDGET + EXTRA_FRAMES + 1;
    let mut harness = RxHarness::new(TOTAL_FRAMES);
    harness.enqueue(0x11);
    harness.inject_after_payload(TOTAL_FRAMES - 1, 0x5a);

    harness.poll().expect("continuous RX poll drains ingress");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.rx.delivered.frames, TOTAL_FRAMES as u64);
    assert_eq!(snapshot.rx.no_guest_buffer.frames, 0);
    assert_eq!(snapshot.wake.wake_notifications, 0);
    assert_eq!(snapshot.wake.wake_notify_ok, 0);
    assert_eq!(snapshot.wake.wake_notify_errors, 0);
    let delivered_prefix = usize::from(harness.used_idx());
    assert_eq!(delivered_prefix, TOTAL_FRAMES);
    let batches = delivered_prefix.div_ceil(RX_IRQ_BATCH_FRAMES);
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), batches);
    assert!(!harness.endpoint.has_pending_ingress());
    assert_used_prefix(&harness, delivered_prefix);
}

#[test]
fn rx_poll_drops_invalid_frames_and_delivers_valid_tail_without_self_wake() {
    let mut harness = RxHarness::new(2);
    let oversized = std::vec![0xee; MAX_FRAME_SIZE + 1];
    for _ in 0..PREVIOUS_RX_POLL_BUDGET - 1 {
        assert!(harness.endpoint.deliver_ingress(&oversized));
    }
    harness.enqueue(0x01);
    harness.enqueue(0x02);

    harness
        .poll()
        .expect("poll drops invalid frames and delivers the valid tail");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.rx.delivered.frames, 2);
    assert_eq!(
        snapshot.rx.drop_invalid_frame.frames,
        (PREVIOUS_RX_POLL_BUDGET - 1) as u64
    );
    assert_eq!(snapshot.wake.wake_notifications, 0);
    assert_eq!(snapshot.wake.wake_notify_ok, 0);
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 2);
    assert_used_prefix(&harness, 2);
    assert!(!harness.endpoint.has_pending_ingress());
}

#[test]
fn rx_poll_exact_old_budget_burst_without_tail_does_not_wake() {
    let mut harness = RxHarness::new(PREVIOUS_RX_POLL_BUDGET);
    for _ in 0..PREVIOUS_RX_POLL_BUDGET {
        harness.enqueue(0x01);
    }

    harness.poll().expect("exact burst RX poll");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.rx.delivered.frames, PREVIOUS_RX_POLL_BUDGET as u64);
    assert_eq!(snapshot.wake.wake_notifications, 0);
    let delivered_prefix = usize::from(harness.used_idx());
    assert_eq!(delivered_prefix, PREVIOUS_RX_POLL_BUDGET);
    let batches = delivered_prefix.div_ceil(RX_IRQ_BATCH_FRAMES);
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), batches);
    assert_used_prefix(&harness, delivered_prefix);
    assert!(!harness.endpoint.has_pending_ingress());
}

#[test]
fn rx_poll_no_guest_buffer_does_not_busy_wake_and_retries_tail() {
    let mut harness = RxHarness::new(PREVIOUS_RX_POLL_BUDGET - 1);
    for _ in 0..PREVIOUS_RX_POLL_BUDGET {
        harness.enqueue(0x01);
    }

    harness
        .poll()
        .expect("missing guest buffer preserves backpressure");

    let snapshot = harness.snapshot();
    assert_eq!(
        snapshot.rx.delivered.frames,
        (PREVIOUS_RX_POLL_BUDGET - 1) as u64
    );
    assert_eq!(snapshot.rx.no_guest_buffer.frames, 1);
    assert_eq!(snapshot.wake.wake_notifications, 0);
    assert_eq!(usize::from(harness.used_idx()), PREVIOUS_RX_POLL_BUDGET - 1);
    assert!(harness.endpoint.has_pending_ingress());

    harness.publish_rx_buffers(PREVIOUS_RX_POLL_BUDGET - 1, 1);
    harness
        .poll()
        .expect("posted buffer drains the retained tail");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.rx.delivered.frames, PREVIOUS_RX_POLL_BUDGET as u64);
    assert_eq!(snapshot.wake.wake_notifications, 0);
    assert_used_prefix(&harness, PREVIOUS_RX_POLL_BUDGET);
    assert!(!harness.endpoint.has_pending_ingress());
}

#[test]
fn rx_poll_irq_failure_with_rejected_wake_preserves_backlog() {
    let available = RX_IRQ_BATCH_FRAMES + 1;
    let mut harness = RxHarness::new(available);
    for byte in 0..available as u8 {
        harness.enqueue(byte);
    }
    harness.sink.set_fail(true);
    harness.wake.set_fail(true);

    let error = harness.poll().expect_err("first batch IRQ pulse fails");
    assert!(matches!(
        error,
        DeviceManagerError::InvalidState {
            operation: "pulse virtio-net RX interrupt",
            ..
        }
    ));

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.rx.delivered.frames, RX_IRQ_BATCH_FRAMES as u64);
    assert_eq!(snapshot.wake.wake_notify_ok, 0);
    assert_eq!(snapshot.wake.wake_notify_errors, 1);
    assert_eq!(harness.used_idx(), RX_IRQ_BATCH_FRAMES as u16);
    assert!(harness.endpoint.has_pending_ingress());
    assert!(harness.wake.ingress_lock_free.load(Ordering::Acquire));

    harness.sink.set_fail(false);
    harness.wake.set_fail(false);
    harness.poll().expect("remaining RX frame is retried");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.rx.delivered.frames, available as u64);
    assert_eq!(snapshot.wake.wake_notify_errors, 1);
    assert_used_prefix(&harness, available);
    assert!(!harness.endpoint.has_pending_ingress());
}

#[test]
fn rx_poll_flushes_prefix_and_retries_no_guest_buffer_frame() {
    let mut harness = RxHarness::new(2);
    for byte in 0..3u8 {
        harness.enqueue(byte);
    }
    harness.poll().expect("RX poll with backpressure");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 1);
    assert_eq!(harness.snapshot().rx.delivered.frames, 2);
    assert_eq!(harness.snapshot().rx.no_guest_buffer.frames, 1);
    assert!(harness.endpoint.has_pending_ingress());
    assert_irq(&harness, 1, 1, 0);

    harness.publish_rx_buffers(2, 1);
    harness.poll().expect("retained frame retried");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 2);
    assert_eq!(harness.snapshot().rx.delivered.frames, 3);
    assert_used_prefix(&harness, 3);
    assert!(!harness.endpoint.has_pending_ingress());
    assert_irq(&harness, 2, 2, 0);
}

#[test]
fn rx_poll_irq_failure_preserves_remaining_ingress_without_replaying_prefix() {
    let available = RX_IRQ_BATCH_FRAMES + 1;
    let mut harness = RxHarness::new(available);
    for byte in 0..available as u8 {
        harness.enqueue(byte);
    }
    harness.sink.set_fail(true);

    let error = harness.poll().expect_err("first batch IRQ pulse fails");
    assert!(matches!(
        error,
        DeviceManagerError::InvalidState {
            operation: "pulse virtio-net RX interrupt",
            ..
        }
    ));
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 1);
    assert_eq!(harness.sink.failures.load(Ordering::Acquire), 1);
    assert_eq!(harness.used_idx(), RX_IRQ_BATCH_FRAMES as u16);
    assert!(harness.endpoint.has_pending_ingress());
    assert_eq!(
        harness.snapshot().rx.delivered.frames,
        RX_IRQ_BATCH_FRAMES as u64
    );
    assert_eq!(harness.snapshot().wake.wake_notify_ok, 1);
    assert_irq(&harness, 1, 0, 1);

    harness.sink.set_fail(false);
    harness.poll().expect("remaining RX frame is retried");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 2);
    assert_eq!(harness.sink.failures.load(Ordering::Acquire), 1);
    assert_eq!(harness.snapshot().rx.delivered.frames, available as u64);
    assert_used_prefix(&harness, available);
    assert!(!harness.endpoint.has_pending_ingress());
    assert_irq(&harness, 2, 1, 1);
    assert!(harness.sink.ingress_lock_free.load(Ordering::Acquire));
}

#[test]
fn rx_poll_reset_has_no_stale_irq_and_rearms_for_new_frames() {
    let mut harness = RxHarness::new(1);
    harness.enqueue(0x10);
    harness.poll().expect("initial RX poll");
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 1);

    harness.write_reg(vc::VIRTIO_MMIO_STATUS, 0);
    harness.enqueue(0x20);
    harness.poll().expect("RX poll during reset");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 1);
    assert!(!harness.endpoint.has_pending_ingress());
    let reset_snapshot = harness.snapshot();
    assert_eq!(reset_snapshot.rx.delivered.frames, 1);
    assert_eq!(reset_snapshot.rx.drop_device_unavailable.frames, 1);
    assert_irq(&harness, 1, 1, 0);

    harness.configure_rx(1);
    harness.enqueue(0x30);
    harness.poll().expect("rearmed RX poll");

    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 2);
    assert_eq!(harness.snapshot().rx.delivered.frames, 2);
    assert_eq!(harness.snapshot().rx.drop_device_unavailable.frames, 1);
    assert_used_prefix(&harness, 1);
    assert!(!harness.endpoint.has_pending_ingress());
    assert_irq(&harness, 2, 2, 0);
}

#[test]
fn rx_batch_preserves_ack_race_repulse() {
    let mut harness = RxHarness::new(3);
    harness.enqueue(0x01);
    harness.poll().expect("first RX batch");
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 1);
    assert_eq!(
        harness.read_reg(vc::VIRTIO_MMIO_INTERRUPT_STATUS),
        VIRTIO_MMIO_INT_VRING
    );

    harness.enqueue(0x02);
    harness.enqueue(0x03);
    harness.poll().expect("second RX batch");
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 2);
    assert_eq!(harness.used_idx(), 3);

    harness.write_reg(vc::VIRTIO_MMIO_INTERRUPT_ACK, VIRTIO_MMIO_INT_VRING);
    assert_eq!(harness.sink.attempts.load(Ordering::Acquire), 3);
    assert_eq!(
        harness.read_reg(vc::VIRTIO_MMIO_INTERRUPT_STATUS),
        VIRTIO_MMIO_INT_VRING
    );
    assert_irq(&harness, 2, 2, 0);
    let snapshot = harness.snapshot();
    assert_eq!(snapshot.irq.mmio_requested, 1);
    assert_eq!(snapshot.irq.mmio_pulses, 1);
}
