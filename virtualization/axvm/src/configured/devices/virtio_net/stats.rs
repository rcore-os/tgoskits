//! Per-port VirtIO-net diagnostic counters and live snapshots.
//!
//! When enabled, counters are owned by one live device instance and use
//! `Relaxed` atomics: they are observability only and never gate forwarding or
//! delivery. The registry stores only a diagnostic counter handle for snapshot
//! enumeration; dropping the device removes its entry, and the monotonic
//! instance id prevents later samples from being subtracted across device
//! lifetimes.
//!
//! Diagnostics are disabled by default. The runtime switch is sampled once
//! when a port is created, so a port keeps its creation-time setting for its
//! whole lifetime: enabling affects only later ports, and disabling leaves
//! already-enabled ports counting until they are recreated.
//! Disabled ports allocate no counters and perform no counting atomics or
//! extra registry locking on the forwarding path.
//!
//! Stage timings use the host monotonic clock only for ports with diagnostics
//! enabled. They are cumulative inclusive wall-clock durations in nanoseconds:
//! nested stages overlap, and the values are not exclusive CPU time. Guest
//! memory timings are accumulated locally per MMIO write or DMA poll and
//! committed once at batch end to avoid per-field atomics.
//! Guest TX switch lock and target-ingress buffer work come from the switch
//! observer and are only attached to ports created with diagnostics enabled.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    vec::Vec,
};

use axvirtio_net::{
    NetError,
    switch::{EgressOutcome, SwitchDropReason, SwitchObserver, SwitchPortId},
};

use crate::host::{HostTime, default_host};

static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
static DIAGNOSTICS_ENABLED: AtomicBool = AtomicBool::new(false);
static LIVE_PORTS: Mutex<BTreeMap<u64, Arc<PortCounters>>> = Mutex::new(BTreeMap::new());
static LIVE_PORT_COUNT: AtomicUsize = AtomicUsize::new(0);

pub(super) fn diagnostics_enabled() -> bool {
    DIAGNOSTICS_ENABLED.load(Ordering::Acquire)
}

pub(super) fn set_diagnostics_enabled(enabled: bool) {
    DIAGNOSTICS_ENABLED.store(enabled, Ordering::Release);
}

fn has_live_ports() -> bool {
    LIVE_PORT_COUNT.load(Ordering::Relaxed) != 0
}

/// Exact frame and byte counts at one named boundary.
///
/// For L2 boundaries, bytes count the complete L2 frame (Ethernet header plus
/// payload) and exclude the `virtio_net_hdr`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetFrameCounters {
    /// Number of frames counted at this boundary.
    pub frames: u64,
    /// Number of frame bytes counted at this boundary.
    pub bytes: u64,
}

impl VirtioNetFrameCounters {
    fn add(self, other: Self) -> Self {
        Self {
            frames: self.frames.saturating_add(other.frames),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

/// Guest MMIO exits routed to this VirtIO-net device.
///
/// These are device-scoped exits, not total VM exits. Interrupts, WFI, other
/// devices, and non-MMIO exits are excluded.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetMmioStats {
    /// Guest MMIO reads dispatched to this device.
    pub read_exits: u64,
    /// Guest MMIO writes dispatched to this device.
    pub write_exits: u64,
    /// Reads that returned a device error.
    pub read_errors: u64,
    /// Writes that returned a device error.
    pub write_errors: u64,
    /// Queue-notify writes naming the RX queue (queue index 0).
    pub guest_queue_notify_rx: u64,
    /// Queue-notify writes naming the TX queue (queue index 1).
    pub guest_queue_notify_tx: u64,
    /// Cumulative wall time spent handling TX queue-notify MMIO writes, in
    /// nanoseconds.
    ///
    /// Covers TX descriptor/frame processing, scoped guest-memory accesses,
    /// switch forwarding, and any completion IRQ pulse. This inclusive time
    /// overlaps the nested timing stages and is not exclusive CPU time.
    pub tx_notify_ns: u64,
    /// Number of TX queue-notify MMIO write attempts included in `tx_notify_ns`.
    pub tx_notify_calls: u64,
}

/// Guest-to-switch/host transmit counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetTxStats {
    /// Total frames reaching the network backend, derived from the mutually
    /// exclusive switch outcome counters below.
    pub l2: VirtioNetFrameCounters,
    /// Frames the switch classified as forwarded.
    pub switch_forwarded: VirtioNetFrameCounters,
    /// Cumulative wall time spent in `VirtualSwitch::switch_from_port` calls
    /// for this port's transmissions, in nanoseconds.
    ///
    /// Includes switch classification, registry lock wait/hold, ingress
    /// delivery (including packet-buffer allocation/copy), and target-port
    /// wake notifications. This overlaps TX MMIO timing and is not exclusive
    /// CPU time.
    pub switch_forward_ns: u64,
    /// Number of switch forwarding calls included in `switch_forward_ns`,
    /// including all forwarded and dropped switch outcomes.
    pub switch_forward_calls: u64,
    /// Cumulative time spent waiting to acquire the switch registry lock while
    /// classifying guest TX frames from this port, in nanoseconds.
    ///
    /// Frames rejected as undersize before lock acquisition are excluded.
    /// Pair with `switch_lock_samples`; this is nested under
    /// `switch_forward_ns` and is not exclusive CPU time.
    pub switch_lock_wait_ns: u64,
    /// Cumulative time holding the switch registry lock while classifying
    /// guest TX frames from this port, in nanoseconds.
    ///
    /// Pair with `switch_lock_samples`; this is nested under
    /// `switch_forward_ns` and is not exclusive CPU time.
    pub switch_lock_hold_ns: u64,
    /// Number of switch registry lock timing samples included in
    /// `switch_lock_wait_ns` and `switch_lock_hold_ns`.
    pub switch_lock_samples: u64,
    /// Actual packet-buffer allocations performed by target ports while
    /// enqueuing frames transmitted from this source port.
    ///
    /// A broadcast or multicast frame can contribute one allocation per
    /// accepted local target.
    pub switch_ingress_allocations: u64,
    /// Actual frame bytes copied into target-port ingress buffers for frames
    /// transmitted from this source port, summed across accepted local target
    /// copies.
    pub switch_ingress_copied_bytes: u64,
    /// Frames dropped by the switch as shorter than an Ethernet header.
    pub switch_drop_undersize: VirtioNetFrameCounters,
    /// Frames dropped because their source MAC did not match the owning port.
    pub switch_drop_source_mac: VirtioNetFrameCounters,
    /// Frames dropped because the source port generation was inactive.
    pub switch_drop_inactive: VirtioNetFrameCounters,
    /// Frames dropped by any other switch reason.
    pub switch_drop_other: VirtioNetFrameCounters,
    /// Forwarded frames that required physical uplink delivery, derived from
    /// the mutually exclusive uplink outcome counters below.
    pub uplink_requested: VirtioNetFrameCounters,
    /// Uplink-requested frames dropped because no physical uplink was installed.
    pub uplink_missing: VirtioNetFrameCounters,
    /// Frames accepted by the physical uplink adapter.
    pub uplink_submitted: VirtioNetFrameCounters,
    /// Frames rejected by the physical uplink with backpressure.
    pub uplink_backpressure: VirtioNetFrameCounters,
    /// Frames rejected by the physical uplink as invalid Ethernet frames.
    pub uplink_invalid: VirtioNetFrameCounters,
}

/// Switch/ingress and guest-buffer receive counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetRxStats {
    /// Frames accepted by this port's bounded ingress queue.
    pub ingress_accepted: VirtioNetFrameCounters,
    /// Frames rejected because the port was inactive.
    pub ingress_inactive_drop: VirtioNetFrameCounters,
    /// Frames rejected because the ingress frame-count bound was full.
    pub ingress_frame_limit_drop: VirtioNetFrameCounters,
    /// Frames rejected because the ingress byte bound was full.
    pub ingress_byte_limit_drop: VirtioNetFrameCounters,
    /// Physical-uplink frames dropped by the guest-MAC loop guard before the
    /// switch; attributed to the guest port that owned the source MAC.
    pub host_reflected_drop: VirtioNetFrameCounters,
    /// L2 frames successfully written into guest RX buffers.
    pub delivered: VirtioNetFrameCounters,
    /// Poll attempts that found no guest RX buffer and requeued the frame.
    /// The same frame can produce more than one requeue event.
    pub no_guest_buffer: VirtioNetFrameCounters,
    /// RX frames dropped because the device, feature set, or link was unavailable.
    pub drop_device_unavailable: VirtioNetFrameCounters,
    /// RX frames dropped for an invalid/oversized frame or RX descriptor chain.
    pub drop_invalid_frame: VirtioNetFrameCounters,
    /// RX frames dropped because guest memory access failed.
    pub drop_guest_memory: VirtioNetFrameCounters,
    /// RX frames dropped because a VirtIO queue operation failed.
    pub drop_queue: VirtioNetFrameCounters,
    /// RX frames dropped for any remaining device-model error.
    pub drop_other: VirtioNetFrameCounters,
}

/// Queue-notification, wake, and poll execution counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetWakeStats {
    /// Calls into the backend's RX queue-notified callback, derived from the
    /// mutually exclusive RX kick outcomes below.
    pub rx_queue_notify_calls: u64,
    /// RX queue kicks that found pending ingress and issued a wake.
    pub rx_kick_wake: u64,
    /// RX queue kicks that arrived while a frame was in flight and requested a
    /// follow-up wake after requeue.
    pub rx_kick_deferred: u64,
    /// RX queue kicks coalesced into an already pending follow-up wake.
    pub rx_kick_coalesced: u64,
    /// RX queue kicks observed with no pending ingress, so no wake was issued.
    pub rx_kick_idle: u64,
    /// Calls to the run work port for this port, derived from the mutually
    /// exclusive work-notify outcomes below.
    pub wake_notifications: u64,
    /// Work-port notifications accepted by the run (`DeviceWorkPort::notify`).
    /// This is the device-boundary wake publication, not a claim about whether
    /// the destination thread was sleeping.
    pub wake_notify_ok: u64,
    /// Work-port notifications rejected by the run (`DeviceWorkPort::notify`).
    pub wake_notify_errors: u64,
    /// Cumulative wall time spent in wake-target notification attempts, in
    /// nanoseconds.
    ///
    /// Includes failed notifications and is recorded on the port being woken.
    /// This is nested under RX-poll, RX-kick, or switch-forward work and is not
    /// exclusive CPU time. Pair with `wake_notifications` for the call count.
    pub work_wake_ns: u64,
    /// Actual `poll_dma` callback executions for this device.
    pub poll_runs: u64,
    /// Cumulative wall time spent executing `poll_dma` callbacks, in
    /// nanoseconds.
    ///
    /// Includes ingress dequeue, guest-memory accesses, RX IRQ pulses, and any
    /// requeue wake path. Nested stages overlap and this is not exclusive CPU
    /// time. Pair with `poll_runs` for the call count.
    pub poll_ns: u64,
}

/// Guest-memory bytes copied through scoped `DeviceContext` capabilities.
///
/// The byte counts include every successfully copied byte in the callback:
/// queue rings, descriptors, the `virtio_net_hdr`, and frame payload. They do
/// not claim to isolate payload-only copying, which the unchanged
/// `axvirtio-net` boundary does not expose separately. Partial progress before
/// an error is also not exposed by `DeviceContext` and is not guessed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetCopyStats {
    /// Guest-memory bytes read during MMIO-write callbacks.
    pub mmio_read_bytes: u64,
    /// Guest-memory bytes written during MMIO-write callbacks.
    pub mmio_write_bytes: u64,
    /// Guest-memory bytes read during DMA-poll callbacks.
    pub poll_read_bytes: u64,
    /// Guest-memory bytes written during DMA-poll callbacks.
    pub poll_write_bytes: u64,
    /// Cumulative wall time spent attempting guest-memory reads through scoped
    /// `DeviceContext` callbacks, in nanoseconds.
    ///
    /// Aggregates MMIO-write and DMA-poll callbacks, includes failed attempts,
    /// and overlaps the enclosing TX/RX timing stage. It is not exclusive CPU
    /// time; `*_bytes` fields still count successful bytes only.
    pub read_ns: u64,
    /// Number of guest-memory read attempts included in `read_ns`.
    pub read_calls: u64,
    /// Cumulative wall time spent attempting guest-memory writes through scoped
    /// `DeviceContext` callbacks, in nanoseconds.
    ///
    /// Aggregates MMIO-write and DMA-poll callbacks, includes failed attempts,
    /// and overlaps the enclosing TX/RX timing stage. It is not exclusive CPU
    /// time; `*_bytes` fields still count successful bytes only.
    pub write_ns: u64,
    /// Number of guest-memory write attempts included in `write_ns`.
    pub write_calls: u64,
}

/// Completion-interrupt pulse counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetIrqStats {
    /// MMIO-triggered interrupt attempts (pulses plus errors).
    pub mmio_requested: u64,
    /// MMIO-triggered interrupt pulses that succeeded.
    pub mmio_pulses: u64,
    /// MMIO-triggered interrupt pulses that failed.
    pub mmio_errors: u64,
    /// RX-delivery interrupt attempts (pulses plus errors).
    pub rx_requested: u64,
    /// RX-delivery interrupt pulses that succeeded.
    pub rx_pulses: u64,
    /// RX-delivery interrupt pulses that failed.
    pub rx_errors: u64,
    /// Cumulative wall time spent in completion-interrupt pulse attempts, in
    /// nanoseconds.
    ///
    /// Includes both MMIO-triggered and RX-delivery attempts, including
    /// failures. Pair with `mmio_requested + rx_requested` for the call count.
    /// This is nested under TX MMIO or RX poll timing and is not exclusive CPU
    /// time.
    pub pulse_ns: u64,
}

/// Point-in-time snapshot for one live VirtIO-net port.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VirtioNetPortStats {
    /// Monotonic identity for this live device lifetime. A recreated port gets
    /// a new value, so observers never subtract across lifetimes.
    pub instance: u64,
    /// Configured VM identifier, when the device build carried one.
    pub vm_id: Option<usize>,
    /// Raw `SwitchPortId::vm_id` field used by the internal L2 switch.
    pub switch_port_vm_id: usize,
    /// `SwitchPortId::generation` field used by the internal L2 switch.
    pub switch_port_generation: usize,
    /// `SwitchPortId::device_index` field used by the internal L2 switch.
    pub switch_port_device_index: u16,
    /// Device-runtime identity used to scope work notifications.
    pub device_id: u32,
    /// Guest MAC address owned by this port.
    pub guest_mac: [u8; 6],
    /// Guest MMIO exit counters.
    pub mmio: VirtioNetMmioStats,
    /// Guest transmit counters.
    pub tx: VirtioNetTxStats,
    /// Guest receive counters.
    pub rx: VirtioNetRxStats,
    /// Queue notification, wake, and poll counters.
    pub wake: VirtioNetWakeStats,
    /// Scoped guest-memory copy counters.
    pub copies: VirtioNetCopyStats,
    /// Completion-interrupt counters.
    pub irq: VirtioNetIrqStats,
}

#[derive(Default)]
struct FrameAtomics {
    frames: AtomicU64,
    bytes: AtomicU64,
}

impl FrameAtomics {
    fn add(&self, byte_len: usize) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(byte_len as u64, Ordering::Relaxed);
    }

    fn snapshot(&self) -> VirtioNetFrameCounters {
        VirtioNetFrameCounters {
            frames: self.frames.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum QueueNotifyKind {
    Rx,
    Tx,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UplinkOutcome {
    Missing,
    Submitted,
    Backpressure,
    Invalid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum IngressOutcome {
    Accepted,
    Inactive,
    FrameLimit,
    ByteLimit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RxKickOutcome {
    Wake,
    Deferred,
    Coalesced,
    Idle,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct TimingBatch {
    pub(super) total_ns: u64,
    pub(super) calls: u64,
}

impl TimingBatch {
    pub(super) fn record(&mut self, elapsed_ns: u64) {
        self.total_ns = self.total_ns.saturating_add(elapsed_ns);
        self.calls = self.calls.saturating_add(1);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CopiedBytes {
    pub(super) read: u64,
    pub(super) write: u64,
    pub(super) read_time: TimingBatch,
    pub(super) write_time: TimingBatch,
}

#[derive(Clone, Copy, Debug)]
struct PortIdentity {
    instance: u64,
    vm_id: Option<usize>,
    switch_port_id: SwitchPortId,
    device_id: u32,
    guest_mac: [u8; 6],
}

#[derive(Default)]
struct PortMeters {
    mmio_read_exits: AtomicU64,
    mmio_write_exits: AtomicU64,
    mmio_read_errors: AtomicU64,
    mmio_write_errors: AtomicU64,
    guest_queue_notify_rx: AtomicU64,
    guest_queue_notify_tx: AtomicU64,
    tx_mmio_notify: TimingAtomics,

    tx_switch_forwarded: FrameAtomics,
    switch_forward: TimingAtomics,
    switch_lock_wait: TimingAtomics,
    switch_lock_hold_ns: AtomicU64,
    switch_ingress_allocations: AtomicU64,
    switch_ingress_copied_bytes: AtomicU64,
    tx_switch_drop_undersize: FrameAtomics,
    tx_switch_drop_source_mac: FrameAtomics,
    tx_switch_drop_inactive: FrameAtomics,
    tx_switch_drop_other: FrameAtomics,
    tx_uplink_missing: FrameAtomics,
    tx_uplink_submitted: FrameAtomics,
    tx_uplink_backpressure: FrameAtomics,
    tx_uplink_invalid: FrameAtomics,

    rx_ingress_accepted: FrameAtomics,
    rx_ingress_inactive_drop: FrameAtomics,
    rx_ingress_frame_limit_drop: FrameAtomics,
    rx_ingress_byte_limit_drop: FrameAtomics,
    rx_host_reflected_drop: FrameAtomics,
    rx_delivered: FrameAtomics,
    rx_no_guest_buffer: FrameAtomics,
    rx_drop_device_unavailable: FrameAtomics,
    rx_drop_invalid_frame: FrameAtomics,
    rx_drop_guest_memory: FrameAtomics,
    rx_drop_queue: FrameAtomics,
    rx_drop_other: FrameAtomics,

    rx_kick_wake: AtomicU64,
    rx_kick_deferred: AtomicU64,
    rx_kick_coalesced: AtomicU64,
    rx_kick_idle: AtomicU64,
    wake_notify_ok: AtomicU64,
    wake_notify_errors: AtomicU64,
    work_wake_ns: AtomicU64,
    poll_runs: AtomicU64,
    rx_poll_ns: AtomicU64,

    mmio_copy_read_bytes: AtomicU64,
    mmio_copy_write_bytes: AtomicU64,
    poll_copy_read_bytes: AtomicU64,
    poll_copy_write_bytes: AtomicU64,
    guest_mem_read: TimingAtomics,
    guest_mem_write: TimingAtomics,

    mmio_irq_pulses: AtomicU64,
    mmio_irq_errors: AtomicU64,
    rx_irq_pulses: AtomicU64,
    rx_irq_errors: AtomicU64,
    irq_pulse_ns: AtomicU64,
}

#[derive(Default)]
struct TimingAtomics {
    total_ns: AtomicU64,
    calls: AtomicU64,
}

impl TimingAtomics {
    fn add_batch(&self, elapsed_ns: u64, calls: u64) {
        if calls == 0 {
            return;
        }
        add_value(&self.total_ns, elapsed_ns);
        add_value(&self.calls, calls);
    }

    fn snapshot(&self) -> TimingBatch {
        TimingBatch {
            total_ns: load(&self.total_ns),
            calls: load(&self.calls),
        }
    }
}

pub(super) struct StageTimer<'a> {
    target: StageTarget<'a>,
    started_ns: u64,
}

#[derive(Clone, Copy)]
enum StageTarget<'a> {
    WithCalls(&'a TimingAtomics),
    DurationOnly(&'a AtomicU64),
}

impl<'a> StageTimer<'a> {
    fn with_calls(counter: &'a TimingAtomics) -> Self {
        Self {
            target: StageTarget::WithCalls(counter),
            started_ns: monotonic_now_ns(),
        }
    }

    fn duration_only(counter: &'a AtomicU64) -> Self {
        Self {
            target: StageTarget::DurationOnly(counter),
            started_ns: monotonic_now_ns(),
        }
    }
}

impl Drop for StageTimer<'_> {
    fn drop(&mut self) {
        let elapsed_ns = monotonic_now_ns().saturating_sub(self.started_ns);
        match self.target {
            StageTarget::WithCalls(counter) => counter.add_batch(elapsed_ns, 1),
            StageTarget::DurationOnly(counter) => add_value(counter, elapsed_ns),
        }
    }
}

pub(super) struct PortCounters {
    identity: PortIdentity,
    meters: PortMeters,
}

impl PortCounters {
    pub(super) fn allocate(
        vm_id: Option<usize>,
        switch_port_id: SwitchPortId,
        device_id: u32,
        guest_mac: [u8; 6],
    ) -> Arc<Self> {
        let instance = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            identity: PortIdentity {
                instance,
                vm_id,
                switch_port_id,
                device_id,
                guest_mac,
            },
            meters: PortMeters::default(),
        })
    }

    pub(super) fn record_mmio_read_exit(&self) {
        increment(&self.meters.mmio_read_exits);
    }

    pub(super) fn record_mmio_write_exit(&self) {
        increment(&self.meters.mmio_write_exits);
    }

    pub(super) fn record_mmio_read_error(&self) {
        increment(&self.meters.mmio_read_errors);
    }

    pub(super) fn record_mmio_write_error(&self) {
        increment(&self.meters.mmio_write_errors);
    }

    pub(super) fn record_guest_queue_notify(&self, kind: QueueNotifyKind) {
        match kind {
            QueueNotifyKind::Rx => increment(&self.meters.guest_queue_notify_rx),
            QueueNotifyKind::Tx => increment(&self.meters.guest_queue_notify_tx),
        }
    }

    pub(super) fn time_tx_mmio_notify(&self) -> StageTimer<'_> {
        StageTimer::with_calls(&self.meters.tx_mmio_notify)
    }

    pub(super) fn time_switch_forward(&self) -> StageTimer<'_> {
        StageTimer::with_calls(&self.meters.switch_forward)
    }

    pub(super) fn record_tx_switch_outcome(&self, outcome: EgressOutcome, frame_len: usize) {
        match outcome {
            EgressOutcome::Forwarded { .. } => self.meters.tx_switch_forwarded.add(frame_len),
            EgressOutcome::Dropped(SwitchDropReason::Undersize) => {
                self.meters.tx_switch_drop_undersize.add(frame_len)
            }
            EgressOutcome::Dropped(SwitchDropReason::SourceMacViolation) => {
                self.meters.tx_switch_drop_source_mac.add(frame_len)
            }
            EgressOutcome::Dropped(SwitchDropReason::InactiveGeneration) => {
                self.meters.tx_switch_drop_inactive.add(frame_len)
            }
            EgressOutcome::Dropped(SwitchDropReason::UnknownUnicast) => {
                self.meters.tx_switch_drop_other.add(frame_len)
            }
        }
    }

    pub(super) fn record_tx_uplink_outcome(&self, outcome: UplinkOutcome, frame_len: usize) {
        match outcome {
            UplinkOutcome::Missing => self.meters.tx_uplink_missing.add(frame_len),
            UplinkOutcome::Submitted => self.meters.tx_uplink_submitted.add(frame_len),
            UplinkOutcome::Backpressure => self.meters.tx_uplink_backpressure.add(frame_len),
            UplinkOutcome::Invalid => self.meters.tx_uplink_invalid.add(frame_len),
        }
    }

    pub(super) fn record_rx_ingress_outcome(&self, outcome: IngressOutcome, frame_len: usize) {
        match outcome {
            IngressOutcome::Accepted => self.meters.rx_ingress_accepted.add(frame_len),
            IngressOutcome::Inactive => self.meters.rx_ingress_inactive_drop.add(frame_len),
            IngressOutcome::FrameLimit => self.meters.rx_ingress_frame_limit_drop.add(frame_len),
            IngressOutcome::ByteLimit => self.meters.rx_ingress_byte_limit_drop.add(frame_len),
        }
    }

    pub(super) fn record_rx_host_reflected_drop(&self, frame_len: usize) {
        self.meters.rx_host_reflected_drop.add(frame_len);
    }

    pub(super) fn record_rx_delivered(&self, frame_len: usize) {
        self.meters.rx_delivered.add(frame_len);
    }

    pub(super) fn record_rx_no_guest_buffer(&self, frame_len: usize) {
        self.meters.rx_no_guest_buffer.add(frame_len);
    }

    pub(super) fn record_rx_poll_error(&self, error: &NetError, frame_len: usize) {
        match error {
            NetError::NotReady | NetError::FeatureNotNegotiated | NetError::LinkDown => {
                self.meters.rx_drop_device_unavailable.add(frame_len)
            }
            NetError::InvalidDescriptor
            | NetError::FrameTooLarge
            | NetError::UnsupportedOffload => self.meters.rx_drop_invalid_frame.add(frame_len),
            NetError::GuestMemoryFault => self.meters.rx_drop_guest_memory.add(frame_len),
            NetError::Queue(_) => self.meters.rx_drop_queue.add(frame_len),
            NetError::Backend(_) => self.meters.rx_drop_other.add(frame_len),
        }
    }

    pub(super) fn record_rx_kick(&self, outcome: RxKickOutcome) {
        match outcome {
            RxKickOutcome::Wake => increment(&self.meters.rx_kick_wake),
            RxKickOutcome::Deferred => increment(&self.meters.rx_kick_deferred),
            RxKickOutcome::Coalesced => increment(&self.meters.rx_kick_coalesced),
            RxKickOutcome::Idle => increment(&self.meters.rx_kick_idle),
        }
    }

    pub(super) fn record_wake_notify_ok(&self) {
        increment(&self.meters.wake_notify_ok);
    }

    pub(super) fn record_wake_notify_error(&self) {
        increment(&self.meters.wake_notify_errors);
    }

    pub(super) fn time_work_wake(&self) -> StageTimer<'_> {
        StageTimer::duration_only(&self.meters.work_wake_ns)
    }

    pub(super) fn record_poll_run(&self) {
        increment(&self.meters.poll_runs);
    }

    pub(super) fn time_rx_poll(&self) -> StageTimer<'_> {
        StageTimer::duration_only(&self.meters.rx_poll_ns)
    }

    pub(super) fn record_mmio_copies(&self, bytes: CopiedBytes) {
        add_bytes(&self.meters.mmio_copy_read_bytes, bytes.read);
        add_bytes(&self.meters.mmio_copy_write_bytes, bytes.write);
        self.record_memory_time(bytes);
    }

    pub(super) fn record_poll_copies(&self, bytes: CopiedBytes) {
        add_bytes(&self.meters.poll_copy_read_bytes, bytes.read);
        add_bytes(&self.meters.poll_copy_write_bytes, bytes.write);
        self.record_memory_time(bytes);
    }

    fn record_memory_time(&self, copied: CopiedBytes) {
        self.meters
            .guest_mem_read
            .add_batch(copied.read_time.total_ns, copied.read_time.calls);
        self.meters
            .guest_mem_write
            .add_batch(copied.write_time.total_ns, copied.write_time.calls);
    }

    pub(super) fn record_mmio_irq_pulse(&self) {
        increment(&self.meters.mmio_irq_pulses);
    }

    pub(super) fn record_mmio_irq_error(&self) {
        increment(&self.meters.mmio_irq_errors);
    }

    pub(super) fn record_rx_irq_pulse(&self) {
        increment(&self.meters.rx_irq_pulses);
    }

    pub(super) fn record_rx_irq_error(&self) {
        increment(&self.meters.rx_irq_errors);
    }

    pub(super) fn time_irq_pulse(&self) -> StageTimer<'_> {
        StageTimer::duration_only(&self.meters.irq_pulse_ns)
    }

    pub(super) fn snapshot(&self) -> VirtioNetPortStats {
        let tx_notify = self.meters.tx_mmio_notify.snapshot();
        let switch_forward = self.meters.switch_forward.snapshot();
        let switch_lock_wait = self.meters.switch_lock_wait.snapshot();
        let guest_read = self.meters.guest_mem_read.snapshot();
        let guest_write = self.meters.guest_mem_write.snapshot();
        let tx_switch_forwarded = self.meters.tx_switch_forwarded.snapshot();
        let tx_switch_drop_undersize = self.meters.tx_switch_drop_undersize.snapshot();
        let tx_switch_drop_source_mac = self.meters.tx_switch_drop_source_mac.snapshot();
        let tx_switch_drop_inactive = self.meters.tx_switch_drop_inactive.snapshot();
        let tx_switch_drop_other = self.meters.tx_switch_drop_other.snapshot();
        let tx_l2 = tx_switch_forwarded
            .add(tx_switch_drop_undersize)
            .add(tx_switch_drop_source_mac)
            .add(tx_switch_drop_inactive)
            .add(tx_switch_drop_other);

        let uplink_missing = self.meters.tx_uplink_missing.snapshot();
        let uplink_submitted = self.meters.tx_uplink_submitted.snapshot();
        let uplink_backpressure = self.meters.tx_uplink_backpressure.snapshot();
        let uplink_invalid = self.meters.tx_uplink_invalid.snapshot();
        let uplink_requested = uplink_missing
            .add(uplink_submitted)
            .add(uplink_backpressure)
            .add(uplink_invalid);

        let rx_kick_wake = load(&self.meters.rx_kick_wake);
        let rx_kick_deferred = load(&self.meters.rx_kick_deferred);
        let rx_kick_coalesced = load(&self.meters.rx_kick_coalesced);
        let rx_kick_idle = load(&self.meters.rx_kick_idle);
        let rx_queue_notify_calls = rx_kick_wake
            .saturating_add(rx_kick_deferred)
            .saturating_add(rx_kick_coalesced)
            .saturating_add(rx_kick_idle);

        let wake_notify_ok = load(&self.meters.wake_notify_ok);
        let wake_notify_errors = load(&self.meters.wake_notify_errors);
        let wake_notifications = wake_notify_ok.saturating_add(wake_notify_errors);

        let mmio_pulses = load(&self.meters.mmio_irq_pulses);
        let mmio_errors = load(&self.meters.mmio_irq_errors);
        let rx_pulses = load(&self.meters.rx_irq_pulses);
        let rx_errors = load(&self.meters.rx_irq_errors);

        VirtioNetPortStats {
            instance: self.identity.instance,
            vm_id: self.identity.vm_id,
            switch_port_vm_id: self.identity.switch_port_id.vm_id,
            switch_port_generation: self.identity.switch_port_id.generation,
            switch_port_device_index: self.identity.switch_port_id.device_index,
            device_id: self.identity.device_id,
            guest_mac: self.identity.guest_mac,
            mmio: VirtioNetMmioStats {
                read_exits: load(&self.meters.mmio_read_exits),
                write_exits: load(&self.meters.mmio_write_exits),
                read_errors: load(&self.meters.mmio_read_errors),
                write_errors: load(&self.meters.mmio_write_errors),
                guest_queue_notify_rx: load(&self.meters.guest_queue_notify_rx),
                guest_queue_notify_tx: load(&self.meters.guest_queue_notify_tx),
                tx_notify_ns: tx_notify.total_ns,
                tx_notify_calls: tx_notify.calls,
            },
            tx: VirtioNetTxStats {
                l2: tx_l2,
                switch_forwarded: tx_switch_forwarded,
                switch_forward_ns: switch_forward.total_ns,
                switch_forward_calls: switch_forward.calls,
                switch_lock_wait_ns: switch_lock_wait.total_ns,
                switch_lock_hold_ns: load(&self.meters.switch_lock_hold_ns),
                switch_lock_samples: switch_lock_wait.calls,
                switch_ingress_allocations: load(&self.meters.switch_ingress_allocations),
                switch_ingress_copied_bytes: load(&self.meters.switch_ingress_copied_bytes),
                switch_drop_undersize: tx_switch_drop_undersize,
                switch_drop_source_mac: tx_switch_drop_source_mac,
                switch_drop_inactive: tx_switch_drop_inactive,
                switch_drop_other: tx_switch_drop_other,
                uplink_requested,
                uplink_missing,
                uplink_submitted,
                uplink_backpressure,
                uplink_invalid,
            },
            rx: VirtioNetRxStats {
                ingress_accepted: self.meters.rx_ingress_accepted.snapshot(),
                ingress_inactive_drop: self.meters.rx_ingress_inactive_drop.snapshot(),
                ingress_frame_limit_drop: self.meters.rx_ingress_frame_limit_drop.snapshot(),
                ingress_byte_limit_drop: self.meters.rx_ingress_byte_limit_drop.snapshot(),
                host_reflected_drop: self.meters.rx_host_reflected_drop.snapshot(),
                delivered: self.meters.rx_delivered.snapshot(),
                no_guest_buffer: self.meters.rx_no_guest_buffer.snapshot(),
                drop_device_unavailable: self.meters.rx_drop_device_unavailable.snapshot(),
                drop_invalid_frame: self.meters.rx_drop_invalid_frame.snapshot(),
                drop_guest_memory: self.meters.rx_drop_guest_memory.snapshot(),
                drop_queue: self.meters.rx_drop_queue.snapshot(),
                drop_other: self.meters.rx_drop_other.snapshot(),
            },
            wake: VirtioNetWakeStats {
                rx_queue_notify_calls,
                rx_kick_wake,
                rx_kick_deferred,
                rx_kick_coalesced,
                rx_kick_idle,
                wake_notifications,
                wake_notify_ok,
                wake_notify_errors,
                work_wake_ns: load(&self.meters.work_wake_ns),
                poll_runs: load(&self.meters.poll_runs),
                poll_ns: load(&self.meters.rx_poll_ns),
            },
            copies: VirtioNetCopyStats {
                mmio_read_bytes: load(&self.meters.mmio_copy_read_bytes),
                mmio_write_bytes: load(&self.meters.mmio_copy_write_bytes),
                poll_read_bytes: load(&self.meters.poll_copy_read_bytes),
                poll_write_bytes: load(&self.meters.poll_copy_write_bytes),
                read_ns: guest_read.total_ns,
                read_calls: guest_read.calls,
                write_ns: guest_write.total_ns,
                write_calls: guest_write.calls,
            },
            irq: VirtioNetIrqStats {
                mmio_requested: mmio_pulses.saturating_add(mmio_errors),
                mmio_pulses,
                mmio_errors,
                rx_requested: rx_pulses.saturating_add(rx_errors),
                rx_pulses,
                rx_errors,
                pulse_ns: load(&self.meters.irq_pulse_ns),
            },
        }
    }
}

impl SwitchObserver for PortCounters {
    fn now_ns(&self) -> u64 {
        monotonic_now_ns()
    }

    fn record_lock_timing(&self, _source: SwitchPortId, wait_ns: u64, hold_ns: u64) {
        self.meters.switch_lock_wait.add_batch(wait_ns, 1);
        add_value(&self.meters.switch_lock_hold_ns, hold_ns);
    }

    fn record_packet_buffer_allocations(&self, _source: SwitchPortId, allocations: u64) {
        add_value(&self.meters.switch_ingress_allocations, allocations);
    }

    fn record_copied_bytes(&self, _source: SwitchPortId, bytes: u64) {
        add_value(&self.meters.switch_ingress_copied_bytes, bytes);
    }
}

pub(super) struct PortStatsRegistration {
    instance: u64,
}

impl Drop for PortStatsRegistration {
    fn drop(&mut self) {
        let mut live = LIVE_PORTS.lock().unwrap_or_else(PoisonError::into_inner);
        live.remove(&self.instance);
        LIVE_PORT_COUNT.store(live.len(), Ordering::Relaxed);
    }
}

pub(super) fn register(counters: Arc<PortCounters>) -> PortStatsRegistration {
    let instance = counters.identity.instance;
    let mut live = LIVE_PORTS.lock().unwrap_or_else(PoisonError::into_inner);
    live.insert(instance, counters);
    LIVE_PORT_COUNT.store(live.len(), Ordering::Relaxed);
    PortStatsRegistration { instance }
}

pub(super) fn snapshots() -> Vec<VirtioNetPortStats> {
    if !has_live_ports() {
        return Vec::new();
    }
    let live: Vec<_> = LIVE_PORTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    let mut snapshots: Vec<_> = live.iter().map(|counters| counters.snapshot()).collect();
    snapshots.sort_by_key(|snapshot| (snapshot.vm_id, snapshot.instance));
    snapshots
}

pub(super) fn stats_for_mac(mac: [u8; 6]) -> Option<Arc<PortCounters>> {
    if !has_live_ports() {
        return None;
    }
    // Newest first: during device replacement, an old diagnostic registration
    // can briefly outlive the MAC reservation that the new device just claimed.
    LIVE_PORTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .rev()
        .find(|counters| counters.identity.guest_mac == mac)
        .cloned()
}

fn increment(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

fn add_value(counter: &AtomicU64, value: u64) {
    if value != 0 {
        counter.fetch_add(value, Ordering::Relaxed);
    }
}

fn add_bytes(counter: &AtomicU64, bytes: u64) {
    add_value(counter, bytes);
}

fn load(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

pub(super) fn monotonic_now_ns() -> u64 {
    default_host()
        .monotonic_time()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEST_MAC: AtomicU64 = AtomicU64::new(1);

    fn unique_test_mac() -> [u8; 6] {
        let value = NEXT_TEST_MAC.fetch_add(1, Ordering::Relaxed) as u32;
        [
            0x02,
            0xa7,
            (value >> 16) as u8,
            (value >> 8) as u8,
            value as u8,
            0x01,
        ]
    }

    #[test]
    fn live_snapshot_is_removed_when_port_registration_drops() {
        let mac = unique_test_mac();
        let counters = PortCounters::allocate(Some(42), SwitchPortId::new(7, 0, 1), 4, mac);
        let instance = counters.identity.instance;
        let registration = register(counters);

        let snapshot = snapshots()
            .into_iter()
            .find(|snapshot| snapshot.instance == instance)
            .expect("registered port must be visible");
        assert_eq!(snapshot.vm_id, Some(42));
        assert_eq!(snapshot.switch_port_vm_id, 7);
        assert_eq!(snapshot.switch_port_device_index, 1);
        assert_eq!(snapshot.device_id, 4);
        assert_eq!(snapshot.guest_mac, mac);
        assert!(stats_for_mac(mac).is_some());

        drop(registration);
        assert!(
            snapshots()
                .iter()
                .all(|snapshot| snapshot.instance != instance),
            "dropping a device must remove its live diagnostic entry"
        );
        assert!(stats_for_mac(mac).is_none());
    }

    #[test]
    fn stage_timings_accumulate_batches_into_snapshot() {
        let mac = unique_test_mac();
        let source = SwitchPortId::new(9, 0, 0);
        let counters = PortCounters::allocate(None, source, 3, mac);
        let mut copied = CopiedBytes {
            read: 10,
            write: 20,
            read_time: TimingBatch {
                total_ns: 40,
                calls: 2,
            },
            write_time: TimingBatch {
                total_ns: 30,
                calls: 1,
            },
        };
        counters.record_mmio_copies(copied);

        copied.read = 5;
        copied.write = 0;
        copied.read_time = TimingBatch {
            total_ns: 10,
            calls: 1,
        };
        copied.write_time = TimingBatch {
            total_ns: 0,
            calls: 2,
        };
        counters.record_poll_copies(copied);

        counters.meters.tx_mmio_notify.add_batch(100, 1);
        counters.meters.tx_mmio_notify.add_batch(50, 2);
        add_value(&counters.meters.rx_poll_ns, 80);
        counters.meters.switch_forward.add_batch(25, 1);
        add_value(&counters.meters.work_wake_ns, 9);
        add_value(&counters.meters.irq_pulse_ns, 7);
        counters.record_lock_timing(source, 11, 17);
        counters.record_lock_timing(source, 0, 0);
        counters.record_packet_buffer_allocations(source, 2);
        counters.record_copied_bytes(source, 128);

        let snapshot = counters.snapshot();
        assert_eq!(snapshot.mmio.tx_notify_ns, 150);
        assert_eq!(snapshot.mmio.tx_notify_calls, 3);
        assert_eq!(snapshot.wake.poll_ns, 80);
        assert_eq!(snapshot.tx.switch_forward_ns, 25);
        assert_eq!(snapshot.tx.switch_forward_calls, 1);
        assert_eq!(snapshot.tx.switch_lock_wait_ns, 11);
        assert_eq!(snapshot.tx.switch_lock_hold_ns, 17);
        assert_eq!(snapshot.tx.switch_lock_samples, 2);
        assert_eq!(snapshot.tx.switch_ingress_allocations, 2);
        assert_eq!(snapshot.tx.switch_ingress_copied_bytes, 128);
        assert_eq!(snapshot.copies.read_ns, 50);
        assert_eq!(snapshot.copies.read_calls, 3);
        assert_eq!(snapshot.copies.write_ns, 30);
        assert_eq!(snapshot.copies.write_calls, 3);
        assert_eq!(snapshot.wake.work_wake_ns, 9);
        assert_eq!(snapshot.irq.pulse_ns, 7);
    }
}
