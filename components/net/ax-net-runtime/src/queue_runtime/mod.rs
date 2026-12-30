//! Queue-level, fixed-CPU network poll runtime.
//!
//! Every physical IRQ source is assigned to an affinity domain.  A domain's
//! hard callbacks and queue processing run on one owner CPU; only move-only DMA
//! tokens cross each SPSC boundary to its link owner.

mod executor;
#[cfg(feature = "irq-test")]
pub(crate) mod irq_probe;
mod notify;
mod state;
#[cfg(all(axtest, feature = "axtest"))]
mod tests;

use alloc::{boxed::Box, collections::VecDeque, format, string::String, sync::Arc, vec, vec::Vec};
use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use ax_sync::RawSpinLock;
use ax_task::{sched::CpuSet, sync::WaitQueue};
use irq_framework::{IrqError, IrqId};
use rd_net::{
    NetError, NetHardIrqEndpoint, NetHardIrqResult, NetIrqSourceId, PreparedNetDevice,
    WifiLinkPolicy, WifiTransaction,
};
use ringbuf::{HeapRb, traits::Split};

pub(crate) use self::executor::QueueFramePort;
pub use self::state::{NetQueueIdentity, NetQueueStats};
use self::{executor::*, notify::QueueNotification, state::PollGroupState};
use crate::config::InterfaceId;
const QUEUE_BUDGET: usize = 64;
const CPU_ROUND_BUDGET: usize = 256;
const WIFI_CONTROL_QUEUE_CAPACITY: usize = 8;

const STATE_IDLE: u8 = 0;
const STATE_SCHEDULED: u8 = 1;
const STATE_POLLING: u8 = 2;
const STATE_DISABLED: u8 = 3;
const STATE_STARTING: u8 = 4;
const STATE_MASK: u8 = 0x0f;
const STATE_MISSED: u8 = 0x80;

const COMMAND_WAIT: u8 = 0;
const COMMAND_START: u8 = 1;
const COMMAND_STOP: u8 = 2;
const COMMAND_QUARANTINE: u8 = 3;
const COMMAND_RUN: u8 = 4;
const COMMAND_PRUNE: u8 = 5;
const COMMAND_PARK: u8 = 6;

// Successful replies echo the command. A late startup reply cannot satisfy
// the park barrier, even if another owner failed during startup.
const ACK_PENDING: u8 = 7;
const ACK_FAILED: u8 = 8;
const ACK_EMPTY: u8 = 9;
const ACK_PARK_FAILED: u8 = 10;

struct WifiCommandCompletion {
    result: RawSpinLock<Option<Result<(), NetError>>>,
    wait: WaitQueue,
}

impl WifiCommandCompletion {
    fn new() -> Self {
        Self {
            result: RawSpinLock::new_initialized(None),
            wait: WaitQueue::new(),
        }
    }

    fn complete(&self, result: Result<(), NetError>) {
        *self.result.lock_irqsave() = Some(result);
        self.wait.notify_all();
    }

    fn wait(&self) -> Result<(), NetError> {
        self.wait
            .wait_until(|| self.result.lock_irqsave().is_some());
        self.result
            .lock_irqsave()
            .take()
            .expect("Wi-Fi completion was published without a result")
    }
}

struct WifiControlRequest {
    transaction: WifiTransaction,
    completion: Arc<WifiCommandCompletion>,
}

struct WifiControlQueue {
    requests: RawSpinLock<VecDeque<WifiControlRequest>>,
    stopped: AtomicBool,
}

impl WifiControlQueue {
    fn new() -> Self {
        Self {
            requests: RawSpinLock::new_initialized(VecDeque::with_capacity(
                WIFI_CONTROL_QUEUE_CAPACITY,
            )),
            stopped: AtomicBool::new(false),
        }
    }

    fn submit(
        &self,
        transaction: WifiTransaction,
        notify: &QueueNotification,
    ) -> Result<(), NetError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(NetError::Stopped);
        }
        let completion = Arc::new(WifiCommandCompletion::new());
        {
            let mut requests = self.requests.lock_irqsave();
            if self.stopped.load(Ordering::Acquire) {
                return Err(NetError::Stopped);
            }
            if requests.len() == WIFI_CONTROL_QUEUE_CAPACITY {
                return Err(NetError::Retry);
            }
            requests.push_back(WifiControlRequest {
                transaction,
                completion: Arc::clone(&completion),
            });
        }
        notify.notify();
        completion.wait()
    }

    fn try_pop(&self) -> Option<WifiControlRequest> {
        self.requests.lock_irqsave().pop_front()
    }

    fn has_pending(&self) -> bool {
        !self.requests.lock_irqsave().is_empty()
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let pending = core::mem::take(&mut *self.requests.lock_irqsave());
        for request in pending {
            request.completion.complete(Err(NetError::Stopped));
        }
    }
}

#[derive(Clone)]
pub(crate) struct WifiRuntimeHandle {
    device_index: usize,
    owner_cpu: usize,
    queue: Arc<WifiControlQueue>,
    notify: Arc<QueueNotification>,
    startup_group: Arc<PollGroupState>,
}

impl WifiRuntimeHandle {
    pub(crate) const fn device_index(&self) -> usize {
        self.device_index
    }

    pub(crate) const fn owner_cpu(&self) -> usize {
        self.owner_cpu
    }

    pub(crate) fn submit(&self, transaction: WifiTransaction) -> Result<(), NetError> {
        self.queue.submit(transaction, &self.notify)
    }
}

/// Runtime initialization or lifecycle error.
#[derive(Debug, thiserror::Error)]
pub enum NetworkRuntimeError {
    /// [`NetworkQueueRuntime::shutdown`] was called after shutdown had already
    /// started.
    #[error("network shutdown has already started")]
    ShutdownAlreadyStarted,
    /// A queue executor worker could not be joined during shutdown.
    #[error("network worker could not be joined: {0}")]
    WorkerJoin(
        /// Underlying task join error.
        ax_task::thread::TaskError,
    ),
    /// IRQ callbacks could not be confirmed quiescent, so backing resources
    /// remain quarantined.
    #[error("network IRQ callbacks could not be synchronized")]
    IrqShutdownUnconfirmed,
    /// Device DMA shutdown could not be confirmed, so backing resources remain
    /// quarantined.
    #[error("network device DMA shutdown was not confirmed")]
    DmaShutdownUnconfirmed,
    /// Prepared device parts were inconsistent with their IRQ bindings or no
    /// active owner CPU was available.
    #[error("network device parts are inconsistent with their IRQ bindings")]
    InvalidTopology,
    /// A queue executor could not be pinned to the specified owner CPU.
    #[error("network queue executor could not be pinned to CPU {0}")]
    WorkerAffinity(usize),
    /// Spawning a queue executor failed for one owner CPU.
    #[error("network queue executor for CPU {cpu} could not be spawned: {source}")]
    WorkerSpawn {
        /// Owner CPU whose executor could not be spawned.
        cpu: usize,
        #[source]
        /// Underlying thread creation error.
        source: ax_task::thread::TaskError,
    },
    /// Device queue initialization failed.
    #[error("network queue initialization failed: {0}")]
    QueueInit(NetError),
    /// Registering a fixed-affinity IRQ action failed.
    #[error("network IRQ registration failed: {0}")]
    IrqRegistration(#[from] PinnedNetIrqError),
    /// Device DMA setup or ownership preparation failed.
    #[error("network DMA setup failed: {0}")]
    Device(#[from] NetError),
    /// Secure Wi-Fi startup could not obtain required entropy.
    #[error("secure Wi-Fi startup entropy failed: {0}")]
    StartupEntropy(#[from] crate::NetError),
}

/// Resolved driver source-id to physical IRQ mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolvedNetIrqSource {
    /// Driver-side identifier for this interrupt source.
    pub source_id: NetIrqSourceId,
    /// Platform interrupt identifier bound to `source_id`.
    pub irq: IrqId,
}

/// One prepared device and its complete, resolved IRQ source map.
pub struct NetworkDeviceInput {
    /// Public device name used for logs, routing, and IRQ action naming.
    pub name: String,
    /// Prepared driver queues, control endpoints, and DMA-owned parts.
    pub device: PreparedNetDevice,
    /// Complete mapping from driver source IDs to physical interrupt IDs.
    pub irq_sources: Vec<ResolvedNetIrqSource>,
    /// Optional bus routing held independently of the protocol-side controller.
    pub interrupt_gate: Option<Box<dyn rd_net::NetInterruptGate>>,
    /// Protocol-side transmit backpressure policy for this device.
    pub tx_queue_discipline: TxQueueDiscipline,
}

/// Protocol-side transmit queue policy for one network device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxQueueDiscipline {
    /// Submit directly to the device and return `Again` when it is busy.
    NoQueue,
    /// Retain frames in submission order while the device is busy.
    Fifo {
        /// Maximum number of frames retained while the device is busy.
        max_frames: NonZeroUsize,
    },
}

/// Result of a bounded hard-IRQ callback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinnedNetIrqOutcome {
    /// The interrupt did not belong to this action.
    Unhandled,
    /// The action handled the interrupt without requesting a task wake.
    Handled,
    /// The action handled the interrupt and scheduled work requiring a wake.
    Wake,
}

/// Move-only callback installed by the OS IRQ adapter.
pub struct PinnedNetIrqAction {
    handler: Box<dyn FnMut() -> PinnedNetIrqOutcome + Send>,
}

impl PinnedNetIrqAction {
    /// Wraps a move-only hard-IRQ callback for registration with an OS adapter.
    pub fn new(handler: impl FnMut() -> PinnedNetIrqOutcome + Send + 'static) -> Self {
        Self {
            handler: Box::new(handler),
        }
    }

    /// Runs the installed callback once and returns its interrupt classification.
    pub fn run(&mut self) -> PinnedNetIrqOutcome {
        (self.handler)()
    }
}

/// OS-specific fixed-affinity IRQ registration error.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PinnedNetIrqError {
    /// The interrupt identifier or owner CPU is invalid.
    #[error("invalid network IRQ or owner CPU")]
    Invalid,
    /// The requested fixed affinity conflicts with an existing shared action.
    #[error("network IRQ affinity conflicts with an existing shared action")]
    AffinityConflict,
    /// Registration or control is busy, including a pending shared message.
    #[error("network IRQ is busy")]
    Busy,
    /// The platform cannot route this interrupt with fixed CPU affinity.
    #[error("fixed network IRQ routing is unsupported")]
    Unsupported,
    /// The platform rejected the IRQ operation for another reason.
    #[error("network IRQ operation failed")]
    Other,
}

impl From<IrqError> for PinnedNetIrqError {
    fn from(err: IrqError) -> Self {
        match err {
            IrqError::InvalidIrq | IrqError::InvalidCpu => Self::Invalid,
            IrqError::Busy => Self::Busy,
            IrqError::Unsupported | IrqError::CpuOffline => Self::Unsupported,
            IrqError::NoMemory
            | IrqError::NotFound
            | IrqError::Timeout
            | IrqError::Controller
            | IrqError::Quarantined
            | IrqError::InIrqContext => Self::Other,
        }
    }
}

/// Move-only registration lease.  It is created disabled.
pub trait PinnedNetIrqRegistration: Send + Sync + 'static {
    /// Returns the fixed CPU that owns this interrupt registration.
    fn owner_cpu(&self) -> usize;
    /// Enables IRQ delivery to the registered action.
    fn enable(&self) -> Result<(), PinnedNetIrqError>;
    /// Masks IRQ delivery and waits until no callback can still be running.
    fn disable_and_synchronize(&self) -> Result<(), PinnedNetIrqError>;
    /// Releases a synchronized registration. The registrar retains responsibility
    /// for retrying an incomplete release after the device owner is gone.
    fn unregister(self: Box<Self>) -> Result<(), PinnedNetIrqError>;
}

/// OS adapter that accepts fixed affinity only.
pub trait PinnedNetIrqRegistrar: Sync {
    /// Registers `action` for `irq` on `owner_cpu` and returns a disabled lease.
    ///
    /// The adapter must reject requests that cannot be routed exclusively to
    /// `owner_cpu`; the caller enables the returned lease after startup state
    /// is fully published.
    fn register(
        &self,
        name: String,
        irq: IrqId,
        owner_cpu: usize,
        action: PinnedNetIrqAction,
    ) -> Result<Box<dyn PinnedNetIrqRegistration>, PinnedNetIrqError>;
}

struct IrqSource {
    name: String,
    irq: IrqId,
    owner_cpu: usize,
    source_id: NetIrqSourceId,
    groups: Vec<(NetHardIrqEndpoint, Arc<PollGroupState>)>,
}

struct RegisteredEndpoint {
    registration: Box<dyn PinnedNetIrqRegistration>,
    shared: Vec<Arc<PollGroupState>>,
}

/// Read-only view of one poll group: its identity, the interface its device is
/// published as, and its counters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetQueueSnapshot {
    /// Identity fixed when the group was built.
    pub identity: NetQueueIdentity,
    /// Publication binds every visible group to exactly one interface.
    pub interface: InterfaceId,
    /// Counters of the group, read field by field; see [`NetQueueStats`] for
    /// what that does and does not guarantee.
    pub stats: NetQueueStats,
}

/// Active channel layout. Each queue moves to exactly one poll group at startup.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NetChannelInfo {
    /// Groups providing reception only.
    pub rx: u32,
    /// Groups providing transmission only.
    pub tx: u32,
    /// Groups servicing both directions.
    pub combined: u32,
    /// All receive queues report hardware checksum status.
    pub rx_checksum: bool,
    /// All transmit queues support transport checksum generation.
    pub tx_checksum: bool,
    /// All transmit queues support TCP segmentation for at least one shared IP version.
    pub tso: bool,
}

/// Read-only metadata. Readers never borrow a control endpoint, an IRQ
/// registration or a worker handle, including during terminal shutdown.
pub(crate) struct QueueDirectory {
    #[cfg(feature = "vsock")]
    pub(crate) protocol_owner_cpu: usize,
    groups: Vec<(InterfaceId, alloc::sync::Weak<PollGroupState>)>,
}

impl QueueDirectory {
    pub(crate) fn snapshots(&self) -> Vec<NetQueueSnapshot> {
        self.groups
            .iter()
            .filter_map(|(interface, group)| {
                let state = group.upgrade()?;
                Some(NetQueueSnapshot {
                    identity: state.identity,
                    interface: *interface,
                    stats: state.stats.snapshot(),
                })
            })
            .collect()
    }

    pub(crate) fn channel_info(&self, interface: InterfaceId) -> Option<NetChannelInfo> {
        use rd_net::TxChecksumCapabilities as Caps;
        let mut info = NetChannelInfo::default();
        let mut rx_valid = true;
        let mut tx_caps = None;
        for (id, state) in &self.groups {
            if *id != interface {
                continue;
            }
            let state = state.upgrade()?;
            match (state.rx_checksum, state.tx_features) {
                (Some(_), Some(_)) => info.combined += 1,
                (Some(_), None) => info.rx += 1,
                (None, Some(_)) => info.tx += 1,
                (None, None) => continue,
            }
            if let Some(enabled) = state.rx_checksum {
                rx_valid &= enabled;
            }
            if let Some(caps) = state.tx_features {
                tx_caps = Some(tx_caps.map_or(caps, |old: Caps| old.intersection(caps)));
            }
        }
        if info.rx + info.tx + info.combined == 0 {
            return None;
        }
        info.rx_checksum = rx_valid && info.rx + info.combined > 0;
        let caps = tx_caps.unwrap_or(Caps::NONE);
        info.tx_checksum = caps.intersection(Caps::TCP_UDP) != Caps::NONE;
        info.tso = caps.intersection(Caps::TSO_IPV4.union(Caps::TSO_IPV6)) != Caps::NONE;
        Some(info)
    }
}

/// Live queue runtime.  Dropping it masks IRQs before stopping executors.
pub(crate) struct NetworkQueueRuntime {
    shutdown_started: bool,
    registrations: Vec<Box<dyn PinnedNetIrqRegistration>>,
    executors: Vec<ExecutorLease>,
    group_states: Vec<Arc<PollGroupState>>,
    controls: Vec<Box<dyn rd_net::NetControlEndpoint>>,
    interrupt_gates: Vec<Option<Box<dyn rd_net::NetInterruptGate>>>,
    wifi_handles: Vec<WifiRuntimeHandle>,
    initial_wifi_policies: Vec<(usize, WifiLinkPolicy)>,
    device_index_map: Vec<Option<usize>>,
    protocol_owner_cpu: usize,
}

impl NetworkQueueRuntime {
    pub(crate) fn discovery_order(&self, device_index: usize) -> usize {
        self.device_index_map
            .iter()
            .position(|&index| index == Some(device_index))
            .expect("published network port must have a discovery order")
    }

    /// Returns the CPU for the primary protocol worker.
    pub fn protocol_owner_cpu(&self) -> usize {
        self.protocol_owner_cpu
    }

    /// Publish stable queue identities and transfer each controller once.
    /// The runtime itself remains private to the terminal shutdown path.
    pub(crate) fn publish(
        &mut self,
        interfaces: &[InterfaceId],
        router: &mut crate::router::Router,
    ) -> QueueDirectory {
        assert_eq!(interfaces.len(), self.controls.len());
        assert_eq!(
            interfaces.len(),
            self.device_index_map.iter().flatten().count()
        );
        let groups = self
            .group_states
            .iter()
            .map(|state| {
                let order = self.device_index_map[state.identity.discovery_order]
                    .expect("active group has a published device");
                state.bind_protocol_owner(crate::namespace::physical_owner(order));
                (interfaces[order], Arc::downgrade(state))
            })
            .collect();
        for (&id, endpoint) in interfaces.iter().zip(core::mem::take(&mut self.controls)) {
            router.bind_control(id, endpoint);
        }
        QueueDirectory {
            #[cfg(feature = "vsock")]
            protocol_owner_cpu: self.protocol_owner_cpu,
            groups,
        }
    }

    pub(crate) fn wifi_handle(&self, device_index: usize) -> Option<WifiRuntimeHandle> {
        self.wifi_handles
            .iter()
            .find(|handle| handle.device_index() == device_index)
            .cloned()
    }

    pub(crate) fn initial_wifi_policy(&self, device_index: usize) -> Option<WifiLinkPolicy> {
        self.initial_wifi_policies
            .iter()
            .find_map(|(index, policy)| (*index == device_index).then_some(*policy))
    }
}

impl NetworkQueueRuntime {
    /// Permanently stops IRQ delivery, joins queue workers and confirms DMA stop.
    /// On failure, backing remains quarantined. The runtime cannot be restarted;
    /// callers transferring memory to another kernel must reject that transfer.
    pub fn shutdown(&mut self) -> Result<(), NetworkRuntimeError> {
        if core::mem::replace(&mut self.shutdown_started, true) {
            return Err(NetworkRuntimeError::ShutdownAlreadyStarted);
        }
        for handle in self.wifi_handles.iter().rev() {
            handle.queue.stop();
            handle.notify.notify();
        }
        let parked = park_executors(&self.executors);
        let masked = mask_interrupts(&mut self.interrupt_gates);
        let release = release_registrations(core::mem::take(&mut self.registrations), masked);
        let irq_synchronized = parked && release.synchronized();
        let runtime_side_resources = (
            core::mem::take(&mut self.group_states),
            core::mem::take(&mut self.controls),
            core::mem::take(&mut self.interrupt_gates),
            core::mem::take(&mut self.wifi_handles),
        );
        for executor in self.executors.iter().rev() {
            executor.stop(irq_synchronized);
        }
        let mut result = if !release.synchronized() {
            Err(NetworkRuntimeError::IrqShutdownUnconfirmed)
        } else if !parked {
            Err(NetworkRuntimeError::DmaShutdownUnconfirmed)
        } else {
            Ok(())
        };
        while let Some(executor) = self.executors.pop() {
            if let Err(error) = executor.join_stopped() {
                result = result.and(Err(error));
            }
        }
        release_or_quarantine(runtime_side_resources, result.is_ok());
        if let IrqRelease::Deferred(error) = release {
            result = result.and(Err(error.into()));
        }
        result
    }
}

impl Drop for NetworkQueueRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl NetworkQueueRuntime {
    /// Validates the device topology, starts fixed-affinity queue executors,
    /// registers IRQ actions, and returns the runtime plus protocol ports.
    ///
    /// On failure, prepared DMA backing is cleaned up when an owner CPU exists
    /// or quarantined when it cannot be proven quiescent.
    pub(crate) fn start(
        devices: Vec<NetworkDeviceInput>,
        registrar: &dyn PinnedNetIrqRegistrar,
        active_cpus: CpuSet,
    ) -> Result<(Self, Vec<QueueFramePort>), NetworkRuntimeError> {
        let topology_len = active_cpus.topology_len();
        let active_cpus = active_cpus
            .iter()
            .map(ax_task::sched::CpuId::as_usize)
            .collect::<Vec<_>>();
        if topology_len == 0 || active_cpus.is_empty() {
            // No owner context exists in which a driver can prove DMA has
            // stopped, so prepared device backing must not be dropped.
            release_or_quarantine(devices, false);
            return Err(NetworkRuntimeError::InvalidTopology);
        }

        let group_irq_sets = match validate_and_collect_irq_sets(&devices) {
            Ok(sets) => sets,
            Err(error) => {
                // The portable parts may already contain hardware-visible
                // descriptor rings, but no owner CPU exists for lifecycle
                // control yet. Preserve them as an early-init quarantine.
                core::mem::forget(devices);
                return Err(error);
            }
        };
        let group_owners = assign_affinity_domains(&group_irq_sets, &active_cpus);
        info!(
            "network queue assignment: active CPUs {active_cpus:?}, group owners {group_owners:?}"
        );
        let mut groups_by_cpu = (0..topology_len)
            .map(|_| Vec::new())
            .collect::<Vec<Vec<QueueGroupExecutor>>>();
        let mut wifi_by_cpu = (0..topology_len)
            .map(|_| Vec::new())
            .collect::<Vec<Vec<WifiExecutorSlot>>>();
        let cpu_notifies = (0..topology_len)
            .map(|_| Arc::new(QueueNotification::new()))
            .collect::<Vec<_>>();
        let mut endpoints = Vec::<IrqSource>::new();
        let mut ports = Vec::with_capacity(devices.len());
        let mut controls = Vec::new();
        let mut interrupt_gates = Vec::with_capacity(devices.len());
        let mut wifi_handles = Vec::new();
        let mut startup_transactions = Vec::new();
        let mut group_states = Vec::new();
        let mut flat_group = 0;

        for (discovery_order, input) in devices.into_iter().enumerate() {
            let PreparedNetDevice {
                info,
                control,
                wifi_control,
                poll_groups,
            } = input.device;
            let mut protocol_groups = Vec::with_capacity(poll_groups.len());
            let mut checksum_capabilities = None;
            let mut wifi_target = None;
            let mut device_group_locations = Vec::with_capacity(poll_groups.len());
            let first_source = endpoints.len();
            for mut group in poll_groups {
                let tx_caps = group.owner.tx().map(|tx| tx.checksum_capabilities());
                if let Some(caps) = tx_caps {
                    checksum_capabilities = Some(
                        checksum_capabilities
                            .map_or(caps, |current: rd_net::TxChecksumCapabilities| {
                                current.intersection(caps)
                            }),
                    );
                }
                let tx_capacity = group
                    .tx_pool
                    .as_ref()
                    .map_or(0, rd_net::NetBufferPool::capacity);
                let owner_cpu = group_owners[flat_group];
                let owner_group_index = groups_by_cpu[owner_cpu].len();
                let shared = Arc::new(PollGroupState::new(
                    NetQueueIdentity {
                        discovery_order,
                        group_id: group.id,
                        owner_cpu,
                    },
                    Arc::clone(&cpu_notifies[owner_cpu]),
                    group.owner.rx().map(|rx| rx.checksum_enabled()),
                    tx_caps,
                ));
                let rx_capacity = group
                    .rx_buffers
                    .as_ref()
                    .map_or(0, rd_net::RxBuffers::capacity);
                let (rx_ready_tx, rx_ready_rx) = HeapRb::new(rx_capacity.max(1)).split();
                // A published completion consumes one replacement. The return
                // ring can hold every detached token, even if the queue owner
                // is preempted while the protocol drains the entire batch.
                let rx_limit = if rx_capacity == 0 {
                    1
                } else {
                    rx_capacity.max(QUEUE_BUDGET)
                };
                let (rx_recycle_tx, rx_recycle_rx) = HeapRb::new(rx_limit).split();
                let (tx_ready_tx, tx_ready_rx) = HeapRb::new(tx_capacity.max(1)).split();
                let (tx_free_tx, tx_free_rx) = HeapRb::new(tx_capacity.max(1)).split();
                for endpoint in group.irq_endpoints.drain(..) {
                    let irq = resolve_endpoint_irq(&input.irq_sources, endpoint.source_id())
                        .expect("network IRQ topology was validated before ownership transfer");
                    // Source numbers are local to one device. Its first endpoint
                    // may acknowledge a read-to-clear ISR for the entire source.
                    // Register one callback so the OS cannot reorder the probes.
                    let source_id = endpoint.source_id();
                    if let Some(source) = endpoints[first_source..]
                        .iter_mut()
                        .find(|source| source.source_id == source_id)
                    {
                        debug_assert_eq!(source.owner_cpu, owner_cpu);
                        source.groups.push((endpoint, Arc::clone(&shared)));
                    } else {
                        endpoints.push(IrqSource {
                            name: format!("{}-s{}", input.name, source_id.get()),
                            irq,
                            owner_cpu,
                            source_id,
                            groups: alloc::vec![(endpoint, Arc::clone(&shared))],
                        });
                    }
                }

                protocol_groups.push(ProtocolGroupPort {
                    can_tx: tx_capacity != 0,
                    rx_ready: rx_ready_rx,
                    rx_recycle: rx_recycle_tx,
                    tx_ready: tx_ready_tx,
                    tx_free: tx_free_rx,
                    tx_spare: None,
                    shared: Arc::clone(&shared),
                });
                groups_by_cpu[owner_cpu].push(QueueGroupExecutor {
                    wifi_startup_group: None,
                    group,
                    rx_ready: rx_ready_tx,
                    rx_recycle: rx_recycle_rx,
                    rx_spares: Vec::with_capacity(rx_limit),
                    rx_extra_buffers: 0,
                    tx_ready: tx_ready_rx,
                    tx_free: tx_free_tx,
                    pending_rx: None,
                    pending_rx_refill: VecDeque::with_capacity(rx_capacity),
                    pending_tx: None,
                    pending_tx_free: None,
                    retry_at: None,
                    shared: Arc::clone(&shared),
                });
                wifi_target.get_or_insert((owner_cpu, owner_group_index, Arc::clone(&shared)));
                device_group_locations.push((owner_cpu, owner_group_index));
                group_states.push(shared);
                flat_group += 1;
            }
            if let Some(wifi_control) = wifi_control {
                let (owner_cpu, group_index, startup_group) =
                    wifi_target.ok_or(NetworkRuntimeError::InvalidTopology)?;
                for (group_cpu, local_index) in device_group_locations {
                    groups_by_cpu[group_cpu][local_index].wifi_startup_group =
                        Some(Arc::clone(&startup_group));
                }
                let queue = Arc::new(WifiControlQueue::new());
                // Held as the discovery order until the surviving devices are
                // renumbered into the published order below.
                let handle = WifiRuntimeHandle {
                    device_index: discovery_order,
                    owner_cpu,
                    queue: Arc::clone(&queue),
                    notify: Arc::clone(&cpu_notifies[owner_cpu]),
                    startup_group,
                };
                if let Some(transaction) = wifi_control.startup_transaction() {
                    startup_transactions.push((handle.clone(), transaction));
                }
                wifi_by_cpu[owner_cpu].push(WifiExecutorSlot {
                    group_index,
                    control: wifi_control,
                    queue,
                    active: None,
                });
                wifi_handles.push(handle);
            }
            controls.push(control);
            interrupt_gates.push(input.interrupt_gate);
            ports.push(QueueFramePort {
                name: input.name,
                mac: info.mac_address,
                groups: protocol_groups,
                tx_queue_discipline: input.tx_queue_discipline,
                pending_tx: VecDeque::new(),
                next_rx: 0,
                next_tx: 0,
                checksum_capabilities: checksum_capabilities
                    .unwrap_or(rd_net::TxChecksumCapabilities::NONE),
            });
        }

        let mut executors = Vec::new();
        let coordinator = Arc::new(WaitQueue::new());
        for (owner_cpu, (groups, wifi)) in groups_by_cpu.into_iter().zip(wifi_by_cpu).enumerate() {
            if groups.is_empty() {
                continue;
            }
            let control = Arc::new(ExecutorControl {
                owner_cpu,
                command: AtomicU8::new(COMMAND_WAIT),
                reply: AtomicU8::new(ACK_PENDING),
                coordinator: Arc::clone(&coordinator),
                startup_error: RawSpinLock::new_initialized(None),
                notify: Arc::clone(&cpu_notifies[owner_cpu]),
            });
            let mut affinity = CpuSet::empty(topology_len);
            if !affinity.insert(ax_task::sched::CpuId::new(owner_cpu as u32)) {
                stop_executors(&mut executors, true);
                return Err(NetworkRuntimeError::InvalidTopology);
            }
            let task_control = Arc::clone(&control);
            let task =
                match ax_task::thread::ThreadBuilder::new(format!("net-queue-cpu{owner_cpu}"))
                    .affinity(affinity)
                    .spawn(move || queue_executor_main(groups, wifi, task_control))
                {
                    Ok(task) => task,
                    Err(source) => {
                        stop_executors(&mut executors, true);
                        return Err(NetworkRuntimeError::WorkerSpawn {
                            cpu: owner_cpu,
                            source,
                        });
                    }
                };
            executors.push(ExecutorLease { control, task });
        }
        if let Some(executor) = wait_startup_phase(&executors, COMMAND_WAIT) {
            let owner_cpu = executor.control.owner_cpu;
            stop_executors(&mut executors, true);
            return Err(NetworkRuntimeError::WorkerAffinity(owner_cpu));
        }

        let mut endpoints = endpoints.into_iter();
        let registrations =
            match register_and_enable_endpoints(registrar, &mut endpoints, &mut interrupt_gates) {
                Ok(registrations) => registrations,
                Err(failure) => {
                    let stopped = stop_executors(&mut executors, failure.synchronized);
                    // Unconsumed endpoints still own hardware. Keep them with
                    // the runtime backing until every callback has retired.
                    release_or_quarantine(
                        (
                            controls,
                            interrupt_gates,
                            ports,
                            wifi_handles,
                            startup_transactions,
                            group_states,
                            cpu_notifies,
                            endpoints,
                        ),
                        stopped,
                    );
                    return Err(failure.error);
                }
            };

        for command in [COMMAND_START, COMMAND_PRUNE] {
            send_command(&executors, command);
            if let Some(executor) = wait_startup_phase(&executors, command) {
                let error = executor
                    .control
                    .startup_error
                    .lock_irqsave()
                    .take()
                    .expect("failed network phase did not report an error");
                let parked = park_executors(&executors);
                let masked = mask_interrupts(&mut interrupt_gates);
                let release = release_registered_endpoints(registrations, masked);
                let stopped = stop_executors(&mut executors, parked && release.synchronized());
                release_or_quarantine(
                    (
                        controls,
                        interrupt_gates,
                        ports,
                        wifi_handles,
                        startup_transactions,
                        group_states,
                        cpu_notifies,
                    ),
                    stopped,
                );
                return Err(NetworkRuntimeError::QueueInit(error));
            }
        }

        let (mut started_ports, device_index_map) = retain_started_ports(ports);
        let registrations = match prune_absent_irq_registrations(
            registrations,
            &mut interrupt_gates,
            &device_index_map,
        ) {
            Ok(registrations) => registrations,
            Err(error) => {
                stop_executors(&mut executors, false);
                release_or_quarantine(
                    (
                        controls,
                        interrupt_gates,
                        started_ports,
                        wifi_handles,
                        startup_transactions,
                        group_states,
                        cpu_notifies,
                    ),
                    false,
                );
                return Err(error.into());
            }
        };

        publish_executors(&mut executors);
        group_states.retain(|state| !state.startup_absent());
        let controls = controls
            .into_iter()
            .enumerate()
            .filter_map(|(index, control)| device_index_map[index].map(|_| control))
            .collect::<Vec<_>>();
        let wifi_handles = wifi_handles
            .into_iter()
            .filter_map(|mut handle| {
                if handle.startup_group.startup_absent() {
                    return None;
                }
                handle.device_index = device_index_map[handle.device_index]?;
                Some(handle)
            })
            .collect::<Vec<_>>();
        let startup_transactions = startup_transactions
            .into_iter()
            .filter_map(|(mut handle, transaction)| {
                if handle.startup_group.startup_absent() {
                    return None;
                }
                handle.device_index = device_index_map[handle.device_index]?;
                Some((handle, transaction))
            })
            .collect::<Vec<_>>();
        let active_group_owners = group_states
            .iter()
            .map(|state| state.identity.owner_cpu)
            .collect::<Vec<_>>();
        let protocol_owner_cpu = select_protocol_owner(&active_group_owners, &active_cpus);
        let mut runtime = NetworkQueueRuntime {
            shutdown_started: false,
            registrations,
            executors,
            group_states,
            controls,
            interrupt_gates,
            wifi_handles,
            initial_wifi_policies: Vec::new(),
            device_index_map,
            protocol_owner_cpu,
        };
        for (handle, transaction) in startup_transactions {
            let transaction =
                prepare_startup_transaction(transaction, super::next_wifi_connection_entropy)?;
            let policy = transaction.link_policy();
            handle.submit(transaction)?;
            if let Some(policy) = policy {
                runtime
                    .initial_wifi_policies
                    .push((handle.device_index(), policy));
            }
        }
        // A wireless startup transaction can have changed the address.
        // Publish the final value by move, before any link worker starts.
        for (control, port) in runtime.controls.iter_mut().zip(&mut started_ports) {
            port.mac = control.mac_address()?;
        }
        Ok((runtime, started_ports))
    }
}

struct IrqStartupFailure {
    error: NetworkRuntimeError,
    synchronized: bool,
}

fn register_and_enable_endpoints(
    registrar: &dyn PinnedNetIrqRegistrar,
    endpoints: &mut impl ExactSizeIterator<Item = IrqSource>,
    gates: &mut [Option<Box<dyn rd_net::NetInterruptGate>>],
) -> Result<Vec<RegisteredEndpoint>, IrqStartupFailure> {
    let mut registrations = Vec::with_capacity(endpoints.len());
    let abort = |error, registrations, masked| IrqStartupFailure {
        error,
        synchronized: release_registered_endpoints(registrations, masked).synchronized(),
    };
    for endpoint in endpoints {
        let owner = endpoint.owner_cpu;
        let registered = match endpoint.register(registrar) {
            Ok(registered) => registered,
            Err(error) => return Err(abort(error.into(), registrations, true)),
        };
        let actual = registered.registration.owner_cpu();
        registrations.push(registered);
        if actual != owner {
            return Err(abort(
                NetworkRuntimeError::InvalidTopology,
                registrations,
                true,
            ));
        }
    }
    // No queue can receive interrupts until every owner has a fixed route.
    for endpoint in &registrations {
        if let Err(error) = endpoint.registration.enable() {
            return Err(abort(error.into(), registrations, true));
        }
    }
    // Enabling the interrupt controller alone does not unmask PCI MSI-X
    // table entries or clear INTx Disable. Open the bus last, before startup.
    for index in 0..gates.len() {
        if let Some(gate) = &mut gates[index]
            && let Err(error) = gate.enable()
        {
            let masked = mask_interrupts(&mut gates[..=index]);
            return Err(abort(
                NetworkRuntimeError::QueueInit(error),
                registrations,
                masked,
            ));
        }
    }
    Ok(registrations)
}

fn mask_interrupts(gates: &mut [Option<Box<dyn rd_net::NetInterruptGate>>]) -> bool {
    let mut masked = true;
    for gate in gates.iter_mut().rev().flatten() {
        if let Err(error) = gate.disable() {
            log::error!("could not fence network device interrupts: {error}");
            masked = false;
        }
    }
    masked
}

impl IrqSource {
    fn register(
        mut self,
        registrar: &dyn PinnedNetIrqRegistrar,
    ) -> Result<RegisteredEndpoint, PinnedNetIrqError> {
        let shared = self
            .groups
            .iter()
            .map(|(_, state)| Arc::clone(state))
            .collect();
        let action = PinnedNetIrqAction::new(move || {
            let mut outcome = PinnedNetIrqOutcome::Unhandled;
            for (irq, state) in &mut self.groups {
                if state.startup_absent() {
                    continue;
                }
                let snapshot = match irq.handle_irq() {
                    NetHardIrqResult::Spurious => {
                        state.stats.spurious.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    NetHardIrqResult::Schedule(snapshot) => Some(snapshot),
                    NetHardIrqResult::ProbeDeferred => None,
                };
                state.schedule_irq(snapshot);
                outcome = PinnedNetIrqOutcome::Wake;
            }
            outcome
        });
        let registration = registrar.register(self.name, self.irq, self.owner_cpu, action)?;
        Ok(RegisteredEndpoint {
            registration,
            shared,
        })
    }
}

fn retain_started_ports(ports: Vec<QueueFramePort>) -> (Vec<QueueFramePort>, Vec<Option<usize>>) {
    let mut device_index_map = vec![None; ports.len()];
    let mut started_ports = Vec::with_capacity(ports.len());
    for (device_index, mut port) in ports.into_iter().enumerate() {
        if port.retain_started_groups() {
            device_index_map[device_index] = Some(started_ports.len());
            started_ports.push(port);
        } else {
            log::warn!(
                "network device {} is not present after owner startup; skipping it",
                port.name
            );
        }
    }
    (started_ports, device_index_map)
}

fn prepare_startup_transaction(
    mut transaction: WifiTransaction,
    next_entropy: impl FnOnce() -> Result<[u8; 32], crate::NetError>,
) -> Result<WifiTransaction, crate::NetError> {
    if transaction.needs_connect_entropy() {
        transaction.provide_connect_entropy(next_entropy()?);
        log::info!("[wifi] secure startup connection entropy prepared");
    }
    Ok(transaction)
}

fn validate_and_collect_irq_sets(
    devices: &[NetworkDeviceInput],
) -> Result<Vec<Vec<IrqId>>, NetworkRuntimeError> {
    let mut sets = Vec::new();
    for input in devices {
        if input.device.poll_groups.is_empty() || input.irq_sources.is_empty() {
            return Err(NetworkRuntimeError::InvalidTopology);
        }
        for group in &input.device.poll_groups {
            if group.irq_endpoints.is_empty() {
                return Err(NetworkRuntimeError::InvalidTopology);
            }
            let mut irqs = Vec::new();
            for endpoint in &group.irq_endpoints {
                let irq = resolve_endpoint_irq(&input.irq_sources, endpoint.source_id())?;
                if !irqs.contains(&irq) {
                    irqs.push(irq);
                }
            }
            sets.push(irqs);
        }
        for source in &input.irq_sources {
            let used = input.device.poll_groups.iter().any(|group| {
                group
                    .irq_endpoints
                    .iter()
                    .any(|endpoint| endpoint.source_id() == source.source_id)
            });
            if !used {
                return Err(NetworkRuntimeError::InvalidTopology);
            }
        }
    }
    Ok(sets)
}

fn resolve_endpoint_irq(
    sources: &[ResolvedNetIrqSource],
    source_id: NetIrqSourceId,
) -> Result<IrqId, NetworkRuntimeError> {
    let mut matches = sources
        .iter()
        .filter(|source| source.source_id == source_id)
        .map(|source| source.irq);
    let irq = matches.next().ok_or(NetworkRuntimeError::InvalidTopology)?;
    if matches.next().is_some() {
        return Err(NetworkRuntimeError::InvalidTopology);
    }
    Ok(irq)
}

fn assign_affinity_domains(irq_sets: &[Vec<IrqId>], active_cpus: &[usize]) -> Vec<usize> {
    let mut parents = (0..irq_sets.len()).collect::<Vec<_>>();
    for left in 0..irq_sets.len() {
        for right in (left + 1)..irq_sets.len() {
            if irq_sets[left]
                .iter()
                .any(|irq| irq_sets[right].contains(irq))
            {
                union(&mut parents, left, right);
            }
        }
    }
    let mut roots = Vec::new();
    let mut owners = Vec::with_capacity(irq_sets.len());
    for index in 0..irq_sets.len() {
        let root = find(&mut parents, index);
        let domain_index = match roots.iter().position(|candidate| *candidate == root) {
            Some(index) => index,
            None => {
                roots.push(root);
                roots.len() - 1
            }
        };
        owners.push(active_cpus[domain_index % active_cpus.len()]);
    }
    owners
}

fn find(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        let grandparent = parents[parents[index]];
        parents[index] = grandparent;
        index = grandparent;
    }
    index
}

fn union(parents: &mut [usize], left: usize, right: usize) {
    let left_root = find(parents, left);
    let right_root = find(parents, right);
    if left_root != right_root {
        let (first, second) = if left_root < right_root {
            (left_root, right_root)
        } else {
            (right_root, left_root)
        };
        parents[second] = first;
    }
}

fn select_protocol_owner(group_owners: &[usize], active_cpus: &[usize]) -> usize {
    active_cpus
        .iter()
        .copied()
        .min_by_key(|cpu| {
            (
                group_owners.iter().filter(|owner| **owner == *cpu).count(),
                *cpu,
            )
        })
        .unwrap_or(0)
}

fn send_command(executors: &[ExecutorLease], command: u8) {
    for executor in executors {
        executor.control.command.store(command, Ordering::Release);
        executor.control.notify.notify();
    }
}

/// Observe the entire phase. Waiting for a particular CPU first can deadlock
/// when it needs an IRQ from a device whose sibling already failed startup.
fn wait_startup_phase(executors: &[ExecutorLease], command: u8) -> Option<&ExecutorLease> {
    let coordinator = &executors.first()?.control.coordinator;
    coordinator.wait_until(|| {
        let mut complete = true;
        for executor in executors {
            let reply = executor.control.reply.load(Ordering::Acquire);
            if reply == ACK_FAILED {
                return true;
            }
            complete &= reply == command;
        }
        complete
    });
    executors
        .iter()
        .find(|worker| worker.control.reply.load(Ordering::Acquire) == ACK_FAILED)
}

fn park_executors(executors: &[ExecutorLease]) -> bool {
    let Some(first) = executors.first() else {
        return true;
    };
    send_command(executors, COMMAND_PARK);
    first.control.coordinator.wait_until(|| {
        executors.iter().all(|worker| {
            matches!(
                worker.control.reply.load(Ordering::Acquire),
                COMMAND_PARK | ACK_PARK_FAILED
            )
        })
    });
    executors
        .iter()
        .all(|worker| worker.control.reply.load(Ordering::Acquire) == COMMAND_PARK)
}

fn release_registered_endpoints(
    registrations: Vec<RegisteredEndpoint>,
    masked: bool,
) -> IrqRelease {
    release_registrations(
        registrations
            .into_iter()
            .map(|registered| registered.registration)
            .collect(),
        masked,
    )
}

fn prune_absent_irq_registrations(
    registrations: Vec<RegisteredEndpoint>,
    gates: &mut [Option<Box<dyn rd_net::NetInterruptGate>>],
    device_index_map: &[Option<usize>],
) -> Result<Vec<Box<dyn PinnedNetIrqRegistration>>, PinnedNetIrqError> {
    let mut masked = true;
    for (gate, device) in gates.iter_mut().zip(device_index_map) {
        if device.is_none()
            && let Some(gate) = gate
        {
            masked &= gate.disable().is_ok();
        }
    }
    let mut started = Vec::new();
    let mut absent = Vec::new();
    for registered in registrations {
        if registered.shared.iter().all(|state| state.startup_absent()) {
            absent.push(registered.registration);
        } else {
            started.push(registered.registration);
        }
    }
    if release_registrations(absent, masked).synchronized() {
        Ok(started)
    } else {
        let masked = mask_interrupts(gates);
        let _ = release_registrations(started, masked);
        Err(PinnedNetIrqError::Other)
    }
}

// A failed final fence retains a disabled action, but no callback can still
// reach the device. Only a failed callback drain requires DMA quarantine.
enum IrqRelease {
    Complete,
    Deferred(PinnedNetIrqError),
    Unsynchronized,
}

impl IrqRelease {
    fn synchronized(&self) -> bool {
        !matches!(self, Self::Unsynchronized)
    }
}

fn release_registrations(
    mut registrations: Vec<Box<dyn PinnedNetIrqRegistration>>,
    masked: bool,
) -> IrqRelease {
    let mut release = IrqRelease::Complete;
    for index in (0..registrations.len()).rev() {
        if registrations[index].disable_and_synchronize().is_err() {
            log::warn!("quarantining network IRQ registration after callback drain failure");
            core::mem::forget(registrations.remove(index));
            release = IrqRelease::Unsynchronized;
        }
    }
    if !masked {
        // A posted device message may still target this route. Fence every
        // callback above but never recycle vector numbers or DMA backing.
        core::mem::forget(registrations);
        return IrqRelease::Unsynchronized;
    }
    for registration in registrations.into_iter().rev() {
        if let Err(error) = registration.unregister()
            && matches!(release, IrqRelease::Complete)
        {
            release = IrqRelease::Deferred(error);
        }
    }
    release
}

fn stop_executors(executors: &mut Vec<ExecutorLease>, irq_synchronized: bool) -> bool {
    for executor in executors.iter().rev() {
        executor.stop(irq_synchronized);
    }
    let mut stopped = irq_synchronized;
    while let Some(executor) = executors.pop() {
        if let Err(error) = executor.join_stopped() {
            log::error!("network owner failed to stop during startup rollback: {error:?}");
            stopped = false;
        }
    }
    stopped
}

fn publish_executors(executors: &mut Vec<ExecutorLease>) {
    let Some(first) = executors.first() else {
        return;
    };
    send_command(executors, COMMAND_RUN);
    first.control.coordinator.wait_until(|| {
        executors.iter().all(|worker| {
            matches!(
                worker.control.reply.load(Ordering::Acquire),
                COMMAND_RUN | ACK_EMPTY
            )
        })
    });
    let mut index = 0;
    while index < executors.len() {
        if executors[index].control.reply.load(Ordering::Acquire) == ACK_EMPTY {
            executors.swap_remove(index).join();
        } else {
            index += 1;
        }
    }
}
