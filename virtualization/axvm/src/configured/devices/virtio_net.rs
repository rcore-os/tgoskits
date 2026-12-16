//! Configured VirtIO MMIO network devices connected by an internal L2 switch.

#[cfg(test)]
mod rx_poll_tests;
mod stats;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::{
    boxed::Box,
    collections::{BTreeSet, VecDeque},
    format,
    string::String,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    vec::Vec,
};

use axdevice::*;
use axdevice_base::{
    BusKind, Device, DeviceAccess, DeviceContext, DeviceError, DmaGrant, InterruptSharing,
    InterruptTrigger, IrqLine, Resource,
};
use axvirtio_common::{
    GuestMemory, NoGuestMemoryAccessor, VirtioError,
    constants::{VIRTIO_MMIO_INT_VRING, VIRTIO_MMIO_QUEUE_NOTIFY},
};
use axvirtio_net::{
    DeviceEvent, MAX_FRAME_SIZE, NetworkBackend, NetworkBackendError, RX_QUEUE_INDEX, RxOutcome,
    TX_QUEUE_INDEX, VirtioMmioNetDevice, VirtioNetConfig,
    switch::{
        EgressOutcome, SwitchDelivery, SwitchObserver, SwitchPort, SwitchPortId,
        SwitchPortRegistration, VirtualSwitch,
    },
};
use axvm_types::GuestPhysAddr;
use axvmconfig::VirtualDeviceRequest;
pub use stats::{
    VirtioNetCopyStats, VirtioNetFrameCounters, VirtioNetIrqStats, VirtioNetMmioStats,
    VirtioNetPortStats, VirtioNetRxStats, VirtioNetTxStats, VirtioNetWakeStats,
};

use super::EMULATED_MMIO_PLACEMENT_ALIGNMENT;
use crate::{ConfiguredDeviceError, ConfiguredModelRegistration, DeviceInstantiationContext};

const MMIO_SLOT: &str = "mmio";
const IRQ_SLOT: &str = "irq";
const MMIO_SIZE: u64 = 0x200;
// Absorb a 256 KiB TCP window (about 180 full-size Ethernet frames) while the
// guest RX queue is not polled. The byte cap preserves the old 64-frame
// worst-case payload bound while allowing more frames during a burst.
const INGRESS_CAPACITY: usize = 256;
const INGRESS_MAX_BYTES: usize = 64 * MAX_FRAME_SIZE;
// Flush RX interrupts in bounded sub-batches while retaining the existing poll
// loop and work scheduling. An isolated frame or the tail of a burst is flushed
// as soon as the poll exits, so it never waits for a later arrival.
const RX_IRQ_BATCH_FRAMES: usize = 16;
// Bound one poll so continuously replenished ingress cannot hold a vCPU
// indefinitely. Frames that fail device delivery still consume this budget.
const RX_POLL_FRAME_BUDGET: usize = 64;

static NEXT_PORT_ID: AtomicUsize = AtomicUsize::new(0);
static INTERNAL_SWITCH: Mutex<Option<Arc<VirtualSwitch>>> = Mutex::new(None);

/// MACs owned by a live guest port, so the physical-ingress glue can drop its
/// own transmitted frames instead of looping guest broadcasts back into the
/// switch. Only task contexts (device build/teardown and the protocol
/// executor's ingress check) touch it, never a vCPU MMIO write or a hard IRQ.
static GUEST_MACS: Mutex<BTreeSet<[u8; 6]>> = Mutex::new(BTreeSet::new());

/// Host NIC MACs a guest port must never claim, so the host interface address
/// stays unambiguous on the LAN.
static HOST_MACS: Mutex<BTreeSet<[u8; 6]>> = Mutex::new(BTreeSet::new());

/// Prefix of the AxVM-managed auto-assignment range. The first octet sets the
/// locally-administered bit (`0x02`) and clears the multicast bit, so every
/// derived address is a valid, nonzero unicast NIC address.
const AUTO_MAC_PREFIX: [u8; 3] = [0x02, 0x41, 0x58];

/// Number of auto-assignable addresses in the managed range (`2^24`).
const AUTO_MAC_RANGE: u32 = 1 << 24;

/// Rotating start hint for the auto-assignment search, so consecutive builds do
/// not all rescan the same low slots. Correctness never depends on this value:
/// the reservation lock makes the candidate check and insert atomic.
static NEXT_AUTO_MAC: AtomicU32 = AtomicU32::new(0);

/// Hypervisor-side adapter for one physical host uplink, implemented by the
/// platform glue that owns the host network stack. It is the only channel by
/// which a guest egress frame reaches that selected interface.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum PhysicalUplinkError {
    /// The bounded host queue cannot accept the frame at this instant.
    #[error("physical uplink queue is full or busy")]
    Backpressure,
    /// The adapter rejected a frame that cannot be transmitted as Ethernet.
    #[error("physical uplink rejected an invalid frame")]
    InvalidFrame,
}

pub trait PhysicalUplink: Send + Sync {
    /// Submits one guest-originated frame for physical transmission.
    ///
    /// Returns an error when the bounded host queue cannot accept the frame.
    /// Must not block or allocate, because it runs in the guest's vCPU
    /// MMIO-write context.
    fn submit_guest_egress(&self, frame: &[u8]) -> Result<(), PhysicalUplinkError>;
}

/// Physical uplink adapter, published exactly once before any guest can send.
///
/// `OnceLock` keeps the guest TX path a lock-free load, so a vCPU MMIO write
/// never blocks on the uplink and host tests without a kernel lock runtime can
/// still transmit through this module.
static PHYSICAL_UPLINK: OnceLock<Arc<dyn PhysicalUplink>> = OnceLock::new();

/// Publishes the physical uplink adapter; returns `false` if one is installed.
pub fn install_physical_uplink(uplink: Arc<dyn PhysicalUplink>) -> bool {
    PHYSICAL_UPLINK.set(uplink).is_ok()
}

/// Returns whether this switch fabric already owns a physical uplink.
pub fn physical_uplink_installed() -> bool {
    PHYSICAL_UPLINK.get().is_some()
}

/// Reserves a host-owned MAC that no guest port may claim.
pub fn reserve_host_mac(mac: [u8; 6]) {
    HOST_MACS
        .lock()
        .expect("virtio-net host MAC set poisoned")
        .insert(mac);
}

/// Returns whether `mac` is reserved for the host interface.
fn is_reserved_host_mac(mac: &[u8; 6]) -> bool {
    HOST_MACS
        .lock()
        .expect("virtio-net host MAC set poisoned")
        .contains(mac)
}

/// Derives the auto MAC for `index` in `0..AUTO_MAC_RANGE`.
fn auto_guest_mac(index: u32) -> [u8; 6] {
    [
        AUTO_MAC_PREFIX[0],
        AUTO_MAC_PREFIX[1],
        AUTO_MAC_PREFIX[2],
        (index >> 16) as u8,
        (index >> 8) as u8,
        index as u8,
    ]
}

/// Returns whether `mac` is the shape every auto-assigned address must have: a
/// nonzero, unicast address with the locally-administered bit set.
fn is_local_unicast_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0 && mac[0] & 2 != 0
}

/// Returns the first index at or after `start` (wrapping within
/// [`AUTO_MAC_RANGE`]) whose auto MAC is neither host-reserved nor already owned
/// by a live guest port. `None` means the managed range is exhausted.
fn next_free_auto_mac_index(
    start: u32,
    host_macs: &BTreeSet<[u8; 6]>,
    guest_macs: &BTreeSet<[u8; 6]>,
) -> Option<u32> {
    let start = start % AUTO_MAC_RANGE;
    (0..AUTO_MAC_RANGE).find_map(|step| {
        let index = (start + step) % AUTO_MAC_RANGE;
        let mac = auto_guest_mac(index);
        (!host_macs.contains(&mac) && !guest_macs.contains(&mac)).then_some(index)
    })
}

/// Renders `mac` as the conventional `xx:xx:xx:xx:xx:xx` text used in logs.
fn format_mac(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Removes a guest MAC when its port is torn down so a VM restart cannot leak
/// stale L2 ownership.
struct GuestMacReservation {
    mac: [u8; 6],
}

impl Drop for GuestMacReservation {
    fn drop(&mut self) {
        GUEST_MACS
            .lock()
            .expect("virtio-net guest MAC set poisoned")
            .remove(&self.mac);
    }
}

/// Why a configured or auto-assigned guest MAC could not be reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum GuestMacReservationError {
    /// The address is reserved for a host interface.
    #[error("guest MAC {0:02x?} is reserved for the host interface")]
    HostOwned([u8; 6]),
    /// Another live guest port already owns the address.
    #[error("guest MAC {0:02x?} is already owned by a live guest port")]
    Duplicate([u8; 6]),
    /// Every address in the managed range is host-reserved or in use.
    #[error("no free locally-administered unicast MAC remains")]
    Exhausted,
}

/// Reserves an explicitly configured `mac` for a live guest port, recording
/// ownership in the same atomic step. A host-owned or already-claimed address
/// fails here, before the switch port is registered, so ownership is never
/// silently overwritten after registration.
fn reserve_guest_mac(mac: [u8; 6]) -> Result<GuestMacReservation, GuestMacReservationError> {
    let mut guest_macs = GUEST_MACS
        .lock()
        .expect("virtio-net guest MAC set poisoned");
    if is_reserved_host_mac(&mac) {
        return Err(GuestMacReservationError::HostOwned(mac));
    }
    // `insert` reports whether the address was absent: one atomic step both
    // detects a duplicate and claims the slot.
    if !guest_macs.insert(mac) {
        return Err(GuestMacReservationError::Duplicate(mac));
    }
    Ok(GuestMacReservation { mac })
}

/// Reserves the next free auto MAC for a live guest port. Holding the guest set
/// lock across the candidate search and the insert is what keeps two concurrent
/// builds from ever choosing the same address.
fn reserve_auto_guest_mac() -> Result<GuestMacReservation, GuestMacReservationError> {
    let mut guest_macs = GUEST_MACS
        .lock()
        .expect("virtio-net guest MAC set poisoned");
    let host_macs = HOST_MACS.lock().expect("virtio-net host MAC set poisoned");
    let start = NEXT_AUTO_MAC.fetch_add(1, Ordering::Relaxed);
    let index = next_free_auto_mac_index(start, &host_macs, &guest_macs)
        .ok_or(GuestMacReservationError::Exhausted)?;
    let mac = auto_guest_mac(index);
    debug_assert!(is_local_unicast_mac(mac));
    guest_macs.insert(mac);
    Ok(GuestMacReservation { mac })
}

/// Catalog entry for `[[devices.virtual]] model = "virtio-net"`.
pub const REGISTRATION: ConfiguredModelRegistration = ConfiguredModelRegistration {
    model: "virtio-net",
    create: create_device_node,
};

pub(super) fn register(
    catalog: &mut crate::ConfiguredDeviceCatalog,
) -> Result<(), ConfiguredDeviceError> {
    catalog.register(module_path!(), REGISTRATION)
}

fn create_device_node(
    id: DeviceNodeId,
    request: &VirtualDeviceRequest,
    context: &DeviceInstantiationContext,
) -> Result<DeviceNodeSpec, ConfiguredDeviceError> {
    let guest_mac = parse_optional_guest_mac(request)?;
    if let Some(mac) = guest_mac
        && is_reserved_host_mac(&mac)
    {
        return Err(invalid_options(
            request,
            "`guest_mac` must differ from the host interface MAC".into(),
        ));
    }
    let controller =
        context
            .default_wired_controller()
            .ok_or_else(|| ConfiguredDeviceError::Instantiation {
                device: request.id.clone(),
                model: request.model.clone(),
                detail: "virtio-net requires a wired interrupt controller".into(),
            })?;
    let model: Arc<dyn DeviceModel> = Arc::new(VirtioNetModel {
        guest_mac,
        controller,
        vm_id: context.vm_id(),
    });
    let mut node = DeviceNodeSpec::virtual_device(id, model);
    if let Some(controller_node) = context.default_wired_controller_node() {
        node = node.with_dependency(controller_node.clone());
    }
    Ok(node)
}

/// Parses the optional `guest_mac`. Omitting the key leaves the final address to
/// be auto-assigned at build time; a present key keeps full validation.
fn parse_optional_guest_mac(
    request: &VirtualDeviceRequest,
) -> Result<Option<[u8; 6]>, ConfiguredDeviceError> {
    if request.options.contains_key("guest_mac") {
        parse_mac(request, "guest_mac").map(Some)
    } else {
        Ok(None)
    }
}

fn parse_mac(request: &VirtualDeviceRequest, key: &str) -> Result<[u8; 6], ConfiguredDeviceError> {
    let values = request
        .options
        .get(key)
        .and_then(toml::Value::as_array)
        .ok_or_else(|| invalid_options(request, format!("missing six-octet array `{key}`")))?;
    if values.len() != 6 {
        return Err(invalid_options(
            request,
            format!("`{key}` must contain exactly six octets"),
        ));
    }
    let mut mac = [0u8; 6];
    for (octet, value) in mac.iter_mut().zip(values) {
        *octet = value
            .as_integer()
            .and_then(|value| u8::try_from(value).ok())
            .ok_or_else(|| invalid_options(request, format!("`{key}` contains a non-u8 octet")))?;
    }
    if mac == [0; 6] || mac[0] & 1 != 0 {
        return Err(invalid_options(
            request,
            format!("`{key}` must be a nonzero unicast MAC address"),
        ));
    }
    Ok(mac)
}

fn invalid_options(request: &VirtualDeviceRequest, detail: String) -> ConfiguredDeviceError {
    ConfiguredDeviceError::InvalidOptions {
        device: request.id.clone(),
        model: request.model.clone(),
        detail,
    }
}

struct VirtioNetModel {
    /// Configured guest MAC, or `None` to auto-assign one at build time.
    guest_mac: Option<[u8; 6]>,
    controller: axdevice_base::InterruptControllerId,
    vm_id: Option<usize>,
}

impl DeviceModel for VirtioNetModel {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        DeviceRequirements::new()
            .with_mmio(
                ResourceSlot::new(MMIO_SLOT)?,
                MMIO_SIZE,
                EMULATED_MMIO_PLACEMENT_ALIGNMENT,
                ResourceRequest::Auto,
            )?
            .with_wired_irq(
                ResourceSlot::new(IRQ_SLOT)?,
                self.controller,
                InterruptTrigger::EdgeTriggered,
                InterruptSharing::Exclusive,
                ResourceRequest::Auto,
            )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        let registers = ResourceSlot::new(MMIO_SLOT).expect("static slot is valid");
        let interrupt = ResourceSlot::new(IRQ_SLOT).expect("static slot is valid");
        DeviceFirmwareSpec::interfaces(
            Some(std::vec![FdtContributionSpec::Conventional(
                FdtNodeSpec::new("virtio_mmio")
                    .with_compatible("virtio,mmio")
                    .with_register(registers.clone())
                    .with_interrupt(interrupt.clone())
                    .with_empty_property("dma-coherent"),
            )]),
            Some(std::vec![AcpiContributionSpec::Conventional(
                AcpiDeviceSpec::new_indexed("VN", "LNRO0005")
                    .with_register(registers)
                    .with_interrupt(interrupt),
            )]),
        )
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let (base, size) = context.mmio(MMIO_SLOT)?;
        let irq = context.irq(IRQ_SLOT)?;
        let irq_id = irq.input().value() as u32;
        let switch = internal_switch();
        let port_id = SwitchPortId::new(NEXT_PORT_ID.fetch_add(1, Ordering::Relaxed), 0, 0);
        let auto_assigned = self.guest_mac.is_none();
        // Reserve the guest MAC in the same step that records ownership, before
        // the port becomes visible to the switch. A configured address that
        // collides with the host or another live guest fails here instead of
        // silently overwriting the ownership set after registration, and the
        // reservation lock keeps two concurrent auto-assignments from picking the
        // same address. Any later failure drops the guard and releases the slot.
        let mac_reservation = match self.guest_mac {
            Some(mac) => reserve_guest_mac(mac),
            None => reserve_auto_guest_mac(),
        }
        .map_err(|error| DeviceManagerError::InvalidConfig {
            operation: "reserve virtio-net guest MAC",
            detail: format!("{error}"),
        })?;
        let guest_mac = mac_reservation.mac;
        let work_device_id = context.work_device_id();
        let (port_stats, stats_registration) = if stats::diagnostics_enabled() {
            let counters = stats::PortCounters::allocate(
                self.vm_id,
                port_id,
                work_device_id.as_u32(),
                guest_mac,
            );
            let registration = stats::register(counters.clone());
            (Some(counters), Some(registration))
        } else {
            (None, None)
        };
        let endpoint = PortEndpoint::new(
            port_id,
            guest_mac,
            switch.clone(),
            port_stats,
            Arc::new(AxvmWakeTarget {
                port: crate::services::DeviceWorkPort::from_device_signal(
                    context
                        .work_port()
                        .ok_or_else(|| DeviceManagerError::InvalidConfig {
                            operation: "bind virtio-net work port",
                            detail: "runtime work capability is unavailable".into(),
                        })?,
                    work_device_id,
                ),
            }),
        );
        let registration = switch.register_owned(endpoint.clone()).map_err(|error| {
            DeviceManagerError::InvalidConfig {
                operation: "register virtio-net switch port",
                detail: format!("{error:?}"),
            }
        })?;
        info!(
            "virtio-net device {} {} guest MAC {}",
            context.work_device_id().as_u32(),
            if auto_assigned {
                "auto-assigned"
            } else {
                "configured with"
            },
            format_mac(&guest_mac),
        );
        endpoint.activate();

        let backend = SwitchBackend {
            endpoint: endpoint.clone(),
            switch,
        };
        let model = Arc::new(
            VirtioMmioNetDevice::new(
                GuestPhysAddr::from(base as usize),
                size as usize,
                backend,
                VirtioNetConfig::new(guest_mac),
                NoGuestMemoryAccessor,
            )
            .map_err(|error| DeviceManagerError::InvalidConfig {
                operation: "construct virtio-net device",
                detail: format!("{error:?}"),
            })?,
        );
        let grant = DmaGrant::new();
        let device = Arc::new(VirtioNetRuntimeDevice {
            model,
            irq,
            grant: grant.clone(),
            endpoint,
            mmio_base: base,
            _registration: registration,
            _mac_reservation: mac_reservation,
            _stats_registration: stats_registration,
            resources: std::vec![
                Resource::MmioRange { base, size },
                Resource::IrqLine {
                    line: irq_id,
                    trigger: InterruptTrigger::EdgeTriggered,
                },
            ]
            .into_boxed_slice(),
        });
        let mut bundle = DeviceBundle::new();
        bundle.add_dma_pollable_device(device.clone(), device, grant);
        Ok(bundle)
    }
}

/// Returns the process-wide internal L2 switch, creating it on first use.
fn internal_switch() -> Arc<VirtualSwitch> {
    let mut slot = INTERNAL_SWITCH
        .lock()
        .expect("virtio-net switch mutex poisoned");
    slot.get_or_insert_with(VirtualSwitch::new).clone()
}

/// Delivers one physical RX frame into the internal L2 switch.
///
/// Frames whose source MAC is owned by a live guest port are dropped, since
/// they are our own transmitted guest traffic reflected back by the LAN and
/// must not be looped into the fabric a second time.
pub fn switch_from_physical_rx(frame: &[u8]) {
    if frame.len() >= 12 {
        let mut source = [0u8; 6];
        source.copy_from_slice(&frame[6..12]);
        let reflected = GUEST_MACS
            .lock()
            .expect("virtio-net guest MAC set poisoned")
            .contains(&source);
        if reflected {
            if let Some(stats) = stats::stats_for_mac(source) {
                stats.record_rx_host_reflected_drop(frame.len());
            }
            return;
        }
    }
    internal_switch().switch_from_uplink(frame);
}

/// Returns point-in-time diagnostic counters for live VirtIO-net ports that
/// were created while diagnostics were enabled.
pub fn virtio_net_stats() -> Vec<VirtioNetPortStats> {
    stats::snapshots()
}

/// Returns whether VirtIO-net ports created after this call collect diagnostics.
pub fn virtio_net_diagnostics_enabled() -> bool {
    stats::diagnostics_enabled()
}

/// Sets whether VirtIO-net ports created after this call collect diagnostics.
///
/// Existing ports keep the setting captured at creation. Disabling does not
/// remove or stop counters on ports that were already created while enabled.
pub fn set_virtio_net_diagnostics_enabled(enabled: bool) {
    stats::set_diagnostics_enabled(enabled);
}

#[derive(Clone)]
struct SwitchBackend {
    endpoint: Arc<PortEndpoint>,
    switch: Arc<VirtualSwitch>,
}

impl NetworkBackend for SwitchBackend {
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkBackendError> {
        let stats = self.endpoint.stats();
        let outcome = {
            let _switch_timer = stats.map(|stats| stats.time_switch_forward());
            let observer = stats.map(|stats| stats as &dyn SwitchObserver);
            self.switch
                .switch_from_port_observed(self.endpoint.id(), frame, observer)
        };
        if let Some(stats) = stats {
            stats.record_tx_switch_outcome(outcome, frame.len());
        }
        if let EgressOutcome::Forwarded { uplink: true } = outcome {
            // Frames that must leave the virtual fabric go to the physical
            // uplink when one is installed. Without a bridge there is no host
            // destination, so the switch still drops the frame locally.
            if let Some(uplink) = PHYSICAL_UPLINK.get() {
                match uplink.submit_guest_egress(frame) {
                    Ok(()) => {
                        if let Some(stats) = stats {
                            stats.record_tx_uplink_outcome(
                                stats::UplinkOutcome::Submitted,
                                frame.len(),
                            );
                        }
                    }
                    Err(PhysicalUplinkError::Backpressure) => {
                        if let Some(stats) = stats {
                            stats.record_tx_uplink_outcome(
                                stats::UplinkOutcome::Backpressure,
                                frame.len(),
                            );
                        }
                        warn!(
                            "physical uplink rejected guest egress: {}",
                            PhysicalUplinkError::Backpressure
                        );
                        return Err(NetworkBackendError::TransmitFailed);
                    }
                    Err(PhysicalUplinkError::InvalidFrame) => {
                        if let Some(stats) = stats {
                            stats.record_tx_uplink_outcome(
                                stats::UplinkOutcome::Invalid,
                                frame.len(),
                            );
                        }
                        warn!(
                            "physical uplink rejected guest egress: {}",
                            PhysicalUplinkError::InvalidFrame
                        );
                        return Err(NetworkBackendError::TransmitFailed);
                    }
                }
            } else {
                if let Some(stats) = stats {
                    stats.record_tx_uplink_outcome(stats::UplinkOutcome::Missing, frame.len());
                }
            }
        }
        Ok(())
    }

    fn rx_queue_notified(&self) {
        // Coalesce kicks with the frame currently being delivered. An idle
        // kick wakes only when ingress has a frame, avoiding a poll from an
        // empty queue. The ingress lock is released before waking because the
        // published poll request takes the same lock.
        if self.endpoint.note_rx_kick() == stats::RxKickOutcome::Wake {
            self.endpoint.notify_ingress();
        }
    }
}

struct PortEndpoint {
    id: SwitchPortId,
    mac: [u8; 6],
    stats: Option<Arc<stats::PortCounters>>,
    ingress: Mutex<IngressQueue>,
    active: AtomicBool,
    wake_target: Arc<dyn WakeTarget>,
    _switch: Arc<VirtualSwitch>,
}

/// One ingress slot may be in delivery while other poll attempts exit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum DeliveryState {
    #[default]
    Idle,
    Delivering,
    DeliveringWithKick,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IngressLimit {
    FrameCount,
    ByteCount,
}

#[derive(Default)]
struct IngressQueue {
    frames: VecDeque<Vec<u8>>,
    // These counts include the frame currently moving through `poll_dma`.
    payload_bytes: usize,
    delivery: DeliveryState,
}

impl IngressQueue {
    fn has_pending_delivery(&self) -> bool {
        self.delivery != DeliveryState::Idle || !self.frames.is_empty()
    }

    fn admission(&self, frame_len: usize) -> Result<(), IngressLimit> {
        let pending_frames = self.frames.len() + usize::from(self.delivery != DeliveryState::Idle);
        if pending_frames >= INGRESS_CAPACITY {
            return Err(IngressLimit::FrameCount);
        }
        if frame_len > INGRESS_MAX_BYTES.saturating_sub(self.payload_bytes) {
            return Err(IngressLimit::ByteCount);
        }
        Ok(())
    }

    fn push_back(&mut self, frame: Vec<u8>) {
        self.payload_bytes += frame.len();
        self.frames.push_back(frame);
    }

    fn requeue_front(&mut self, frame: Vec<u8>) -> bool {
        debug_assert_ne!(self.delivery, DeliveryState::Idle);
        let notify = self.delivery == DeliveryState::DeliveringWithKick;
        self.frames.push_front(frame);
        self.delivery = DeliveryState::Idle;
        notify
    }

    fn pop_front(&mut self) -> Option<Vec<u8>> {
        if self.delivery != DeliveryState::Idle {
            return None;
        }
        let frame = self.frames.pop_front()?;
        self.delivery = DeliveryState::Delivering;
        Some(frame)
    }

    fn complete_in_flight(&mut self, frame_len: usize) {
        debug_assert!(self.delivery != DeliveryState::Idle);
        self.payload_bytes = self
            .payload_bytes
            .checked_sub(frame_len)
            .expect("virtio-net ingress byte accounting underflow");
        self.delivery = DeliveryState::Idle;
    }

    fn note_rx_kick(&mut self) -> stats::RxKickOutcome {
        match self.delivery {
            DeliveryState::Idle if self.frames.is_empty() => stats::RxKickOutcome::Idle,
            DeliveryState::Idle => stats::RxKickOutcome::Wake,
            DeliveryState::Delivering => {
                self.delivery = DeliveryState::DeliveringWithKick;
                stats::RxKickOutcome::Deferred
            }
            DeliveryState::DeliveringWithKick => stats::RxKickOutcome::Coalesced,
        }
    }
}

trait WakeTarget: Send + Sync {
    fn notify(&self) -> Result<(), crate::runtime::queue::SignalError>;
}

struct AxvmWakeTarget {
    port: crate::services::DeviceWorkPort,
}

impl WakeTarget for AxvmWakeTarget {
    fn notify(&self) -> Result<(), crate::runtime::queue::SignalError> {
        // Publish the poll request before kicking vCPU0. Polling synchronously
        // from the sender's device access would let two VM device runtimes
        // re-enter each other.
        let result = self.port.notify();
        if let Err(error) = &result {
            debug!("virtio-net RX work port rejected notification: {error}");
        }
        result
    }
}

impl PortEndpoint {
    fn new(
        id: SwitchPortId,
        mac: [u8; 6],
        switch: Arc<VirtualSwitch>,
        stats: Option<Arc<stats::PortCounters>>,
        wake_target: Arc<dyn WakeTarget>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            mac,
            stats,
            ingress: Mutex::new(IngressQueue::default()),
            active: AtomicBool::new(false),
            wake_target,
            _switch: switch,
        })
    }

    fn activate(&self) {
        self.active.store(true, Ordering::Release);
    }

    fn deliver_ingress_impl(&self, frame: &[u8], report_work: bool) -> SwitchDelivery {
        let (outcome, work) = {
            let mut ingress = self.lock_ingress();
            if !self.is_active() {
                (stats::IngressOutcome::Inactive, None)
            } else {
                match ingress.admission(frame.len()) {
                    Ok(()) => {
                        let buffered: Vec<u8> = frame.into();
                        // `frame.into()` owns one contiguous packet buffer for
                        // a non-empty frame and copies the complete frame.
                        let work = report_work
                            .then(|| (u64::from(buffered.capacity() != 0), buffered.len() as u64));
                        ingress.push_back(buffered);
                        (stats::IngressOutcome::Accepted, work)
                    }
                    Err(IngressLimit::FrameCount) => (stats::IngressOutcome::FrameLimit, None),
                    Err(IngressLimit::ByteCount) => (stats::IngressOutcome::ByteLimit, None),
                }
            }
        };
        if let Some(stats) = self.stats.as_deref() {
            stats.record_rx_ingress_outcome(outcome, frame.len());
        }
        let accepted = outcome == stats::IngressOutcome::Accepted;
        if !report_work {
            return SwitchDelivery {
                accepted,
                packet_buffer_allocations: None,
                copied_bytes: None,
            };
        }
        let (packet_buffer_allocations, copied_bytes) = work.unwrap_or((0, 0));
        SwitchDelivery {
            accepted,
            packet_buffer_allocations: Some(packet_buffer_allocations),
            copied_bytes: Some(copied_bytes),
        }
    }

    fn pop_ingress(&self) -> Option<Vec<u8>> {
        self.lock_ingress().pop_front()
    }

    fn requeue_ingress(&self, frame: Vec<u8>) {
        let notify = self.lock_ingress().requeue_front(frame);
        if notify {
            self.notify_ingress();
        }
    }

    fn complete_ingress(&self, frame_len: usize) {
        self.lock_ingress().complete_in_flight(frame_len);
    }

    fn note_rx_kick(&self) -> stats::RxKickOutcome {
        let outcome = self.lock_ingress().note_rx_kick();
        if let Some(stats) = self.stats.as_deref() {
            stats.record_rx_kick(outcome);
        }
        outcome
    }

    fn stats(&self) -> Option<&stats::PortCounters> {
        self.stats.as_deref()
    }

    fn has_pending_ingress(&self) -> bool {
        self.lock_ingress().has_pending_delivery()
    }

    fn notify_if_pending_ingress(&self) {
        if self.has_pending_ingress() {
            self.notify_ingress();
        }
    }

    fn lock_ingress(&self) -> MutexGuard<'_, IngressQueue> {
        self.ingress
            .lock()
            .expect("virtio-net ingress mutex poisoned")
    }
}

#[cfg(test)]
impl PortEndpoint {
    /// Non-blocking ingress probe used by tests to prove the wake path does not
    /// observe the endpoint's ingress lock as held.
    fn try_lock_ingress(&self) -> Result<MutexGuard<'_, IngressQueue>, ()> {
        self.ingress.try_lock().map_err(|_| ())
    }
}

impl SwitchPort for PortEndpoint {
    fn id(&self) -> SwitchPortId {
        self.id
    }

    fn guest_mac(&self) -> [u8; 6] {
        self.mac
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn deliver_ingress(&self, frame: &[u8]) -> bool {
        self.deliver_ingress_impl(frame, false).accepted
    }

    fn deliver_ingress_observed(&self, frame: &[u8]) -> SwitchDelivery {
        self.deliver_ingress_impl(frame, true)
    }

    fn notify_ingress(&self) {
        let stats = self.stats.as_deref();
        let result = {
            let _wake_timer = stats.map(|stats| stats.time_work_wake());
            self.wake_target.notify()
        };
        match result {
            Ok(()) => {
                if let Some(stats) = stats {
                    stats.record_wake_notify_ok();
                }
            }
            Err(_) => {
                if let Some(stats) = stats {
                    stats.record_wake_notify_error();
                }
            }
        }
    }
}

struct ScopedDeviceMemory<'a> {
    context: &'a mut dyn DeviceContext,
    grant: &'a DmaGrant,
    copied: Option<stats::CopiedBytes>,
}

impl<'a> ScopedDeviceMemory<'a> {
    fn new(
        context: &'a mut dyn DeviceContext,
        grant: &'a DmaGrant,
        counters: Option<&stats::PortCounters>,
    ) -> Self {
        Self {
            context,
            grant,
            copied: counters.map(|_| stats::CopiedBytes::default()),
        }
    }

    fn finish(self) -> Option<stats::CopiedBytes> {
        self.copied
    }
}

impl GuestMemory for ScopedDeviceMemory<'_> {
    fn read(&mut self, guest_addr: GuestPhysAddr, data: &mut [u8]) -> Result<(), VirtioError> {
        let started_ns = self.copied.as_ref().map(|_| stats::monotonic_now_ns());
        let result = self.context.read_guest_memory(self.grant, guest_addr, data);
        if let (Some(copied), Some(started_ns)) = (&mut self.copied, started_ns) {
            copied
                .read_time
                .record(stats::monotonic_now_ns().saturating_sub(started_ns));
            if result.is_ok() {
                copied.read = copied.read.saturating_add(data.len() as u64);
            }
        }
        result.map_err(|_| VirtioError::InvalidAddress)
    }

    fn write(&mut self, guest_addr: GuestPhysAddr, data: &[u8]) -> Result<(), VirtioError> {
        let started_ns = self.copied.as_ref().map(|_| stats::monotonic_now_ns());
        let result = self
            .context
            .write_guest_memory(self.grant, guest_addr, data);
        if let (Some(copied), Some(started_ns)) = (&mut self.copied, started_ns) {
            copied
                .write_time
                .record(stats::monotonic_now_ns().saturating_sub(started_ns));
            if result.is_ok() {
                copied.write = copied.write.saturating_add(data.len() as u64);
            }
        }
        result.map_err(|_| VirtioError::InvalidAddress)
    }
}

struct VirtioNetRuntimeDevice {
    model: Arc<VirtioMmioNetDevice<SwitchBackend, NoGuestMemoryAccessor>>,
    irq: IrqLine,
    grant: DmaGrant,
    endpoint: Arc<PortEndpoint>,
    mmio_base: u64,
    _registration: SwitchPortRegistration,
    /// Removes this guest MAC from the loop-guard set when the device drops.
    _mac_reservation: GuestMacReservation,
    /// Removes this device's live diagnostic entry when the device drops.
    _stats_registration: Option<stats::PortStatsRegistration>,
    resources: Box<[Resource]>,
}

impl Device for VirtioNetRuntimeDevice {
    fn name(&self) -> &str {
        "virtio-net"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        let stats = self.endpoint.stats();
        if let Some(stats) = stats {
            stats.record_mmio_read_exit();
        }
        let result = if access.bus() != BusKind::Mmio {
            Err(DeviceError::OutOfRange {
                addr: access.address(),
            })
        } else {
            self.model
                .mmio_read(
                    GuestPhysAddr::from(access.address() as usize),
                    access.width(),
                )
                .map(|value| value as u64)
                .map_err(map_virtio_error)
        };
        if result.is_err()
            && let Some(stats) = stats
        {
            stats.record_mmio_read_error();
        }
        result
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        let stats = self.endpoint.stats();
        if let Some(stats) = stats {
            stats.record_mmio_write_exit();
        }
        if access.bus() != BusKind::Mmio {
            if let Some(stats) = stats {
                stats.record_mmio_write_error();
            }
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let queue_notify = stats.and_then(|_| self.queue_notify_kind(access, value));
        let _tx_notify_timer = if queue_notify == Some(stats::QueueNotifyKind::Tx) {
            stats.map(|stats| stats.time_tx_mmio_notify())
        } else {
            None
        };
        let mut memory = ScopedDeviceMemory::new(context, &self.grant, stats);
        let event_result = self.model.mmio_write_with_memory(
            GuestPhysAddr::from(access.address() as usize),
            access.width(),
            value as usize,
            &mut memory,
        );
        if let (Some(stats), Some(copied)) = (stats, memory.finish()) {
            stats.record_mmio_copies(copied);
        }
        let event = match event_result {
            Ok(event) => event,
            Err(error) => {
                if let Some(stats) = stats {
                    stats.record_mmio_write_error();
                }
                return Err(map_virtio_error(error));
            }
        };
        if let Some(kind) = queue_notify
            && let Some(stats) = stats
        {
            stats.record_guest_queue_notify(kind);
        }
        if let Err(error) = self.pulse_if_pending(event, stats) {
            if let Some(stats) = stats {
                stats.record_mmio_write_error();
            }
            return Err(error);
        }
        Ok(())
    }
}

impl DmaPollableDeviceOps for VirtioNetRuntimeDevice {
    fn poll_dma(
        &self,
        _now_ns: u64,
        context: &mut dyn DeviceContext,
        grant: &DmaGrant,
    ) -> DeviceManagerResult {
        let stats = self.endpoint.stats();
        let _poll_timer = stats.map(|stats| stats.time_rx_poll());
        if let Some(stats) = stats {
            stats.record_poll_run();
        }
        let mut memory = ScopedDeviceMemory::new(context, grant, stats);
        let mut polled_frames = 0usize;
        let mut batch_frames = 0usize;
        let mut batch_irq_pending = false;
        let mut irq_failure = None;
        let mut stopped_for_guest_buffer = false;

        while polled_frames < RX_POLL_FRAME_BUDGET {
            let Some(frame) = self.endpoint.pop_ingress() else {
                break;
            };
            polled_frames += 1;
            batch_frames += 1;
            let frame_len = frame.len();
            match self.model.receive_frame_with_memory(&frame, &mut memory) {
                Ok(RxOutcome::Delivered {
                    frame_len: delivered_len,
                    notify,
                }) => {
                    batch_irq_pending |= notify;
                    if let Some(stats) = stats {
                        stats.record_rx_delivered(delivered_len);
                    }
                    // Complete the in-flight ingress slot before any batch IRQ
                    // flush, outside both the ingress and device queue locks.
                    self.endpoint.complete_ingress(frame_len);
                }
                Ok(RxOutcome::NoGuestBuffer) => {
                    if let Some(stats) = stats {
                        stats.record_rx_no_guest_buffer(frame_len);
                    }
                    self.endpoint.requeue_ingress(frame);
                    stopped_for_guest_buffer = true;
                    break;
                }
                Err(error) => {
                    if let Some(stats) = stats {
                        stats.record_rx_poll_error(&error, frame_len);
                    }
                    self.endpoint.complete_ingress(frame_len);
                    warn!("virtio-net drops an ingress frame: {error:?}");
                }
            }

            if batch_frames >= RX_IRQ_BATCH_FRAMES {
                batch_frames = 0;
                if let Err(error) = self.flush_rx_irq(&mut batch_irq_pending, stats) {
                    irq_failure = Some(error);
                    break;
                }
            }
        }

        let frame_budget_exhausted = polled_frames == RX_POLL_FRAME_BUDGET;
        if irq_failure.is_none() {
            irq_failure = self.flush_rx_irq(&mut batch_irq_pending, stats).err();
        }
        // A budget-exhausted poll still needs a follow-up when frames remain,
        // except when the last frame found no guest buffer: waking then would
        // spin without progress.
        if irq_failure.is_some() || (frame_budget_exhausted && !stopped_for_guest_buffer) {
            self.endpoint.notify_if_pending_ingress();
        }

        if let (Some(stats), Some(copied)) = (stats, memory.finish()) {
            stats.record_poll_copies(copied);
        }

        match irq_failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl VirtioNetRuntimeDevice {
    fn flush_rx_irq(
        &self,
        pending: &mut bool,
        stats: Option<&stats::PortCounters>,
    ) -> DeviceManagerResult {
        if !core::mem::take(pending) {
            return Ok(());
        }
        // The interrupt status is the device's authoritative VRING pending bit:
        // reset clears it, while a completion raised after an ISR read keeps it
        // set and ACK itself re-pulses, so batching cannot swallow that race.
        if !self.model.is_driver_ok()
            || (self.model.interrupt_status() & VIRTIO_MMIO_INT_VRING) == 0
        {
            return Ok(());
        }
        // Count one actual pulse attempt per emitted batch; coalesced frames do
        // not inflate the requested, pulse, or error counters.
        let result = {
            let _pulse_timer = stats.map(|stats| stats.time_irq_pulse());
            self.irq.pulse()
        };
        match result {
            Ok(()) => {
                if let Some(stats) = stats {
                    stats.record_rx_irq_pulse();
                }
                Ok(())
            }
            Err(error) => {
                if let Some(stats) = stats {
                    stats.record_rx_irq_error();
                }
                Err(DeviceManagerError::InvalidState {
                    operation: "pulse virtio-net RX interrupt",
                    detail: format!("{error}"),
                })
            }
        }
    }

    fn queue_notify_kind(
        &self,
        access: &DeviceAccess,
        value: u64,
    ) -> Option<stats::QueueNotifyKind> {
        let offset = access.address().checked_sub(self.mmio_base)?;
        if offset != VIRTIO_MMIO_QUEUE_NOTIFY as u64 {
            return None;
        }
        match value as u16 {
            RX_QUEUE_INDEX => Some(stats::QueueNotifyKind::Rx),
            TX_QUEUE_INDEX => Some(stats::QueueNotifyKind::Tx),
            _ => None,
        }
    }

    fn pulse_if_pending(
        &self,
        event: DeviceEvent,
        stats: Option<&stats::PortCounters>,
    ) -> Result<(), DeviceError> {
        if event == DeviceEvent::InterruptPending {
            let result = {
                let _pulse_timer = stats.map(|stats| stats.time_irq_pulse());
                self.irq.pulse()
            };
            match result {
                Ok(()) => {
                    if let Some(stats) = stats {
                        stats.record_mmio_irq_pulse();
                    }
                }
                Err(error) => {
                    if let Some(stats) = stats {
                        stats.record_mmio_irq_error();
                    }
                    return Err(DeviceError::Backend {
                        operation: "pulse virtio-net interrupt",
                        detail: format!("{error}"),
                    });
                }
            }
        }
        Ok(())
    }
}

fn map_virtio_error(error: VirtioError) -> DeviceError {
    DeviceError::InvalidInput {
        operation: "access virtio-net MMIO transport",
        detail: format!("{error:?}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use super::*;

    /// `WakeTarget` that records the wake count and re-enters the endpoint from
    /// inside `notify`, mirroring what a real wake does: `notify_vm` publishes a
    /// device poll request whose later `poll_dma` run takes the ingress lock
    /// again.
    ///
    /// The endpoint is held weakly so the endpoint -> wake-target -> endpoint
    /// ownership chain stays acyclic.
    #[derive(Default)]
    struct RecordingWakeTarget {
        notifications: AtomicUsize,
        ingress_lock_free_in_notify: AtomicBool,
        endpoint: Mutex<Option<Weak<PortEndpoint>>>,
    }

    impl WakeTarget for RecordingWakeTarget {
        fn notify(&self) -> Result<(), crate::runtime::queue::SignalError> {
            let endpoint = {
                let slot = self.endpoint.lock().expect("wake endpoint slot poisoned");
                slot.as_ref().and_then(Weak::upgrade)
            };
            if let Some(endpoint) = endpoint {
                // `try_lock` rather than `lock` keeps a lock-order regression
                // from hanging the test thread; it fails the assertion instead.
                if endpoint.try_lock_ingress().is_ok() {
                    self.ingress_lock_free_in_notify
                        .store(true, Ordering::Release);
                }
            }
            self.notifications.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    fn test_port_stats(port_id: SwitchPortId, mac: [u8; 6]) -> Arc<stats::PortCounters> {
        stats::PortCounters::allocate(None, port_id, 0, mac)
    }

    fn port_snapshot(endpoint: &PortEndpoint) -> VirtioNetPortStats {
        endpoint
            .stats()
            .expect("test endpoint must have diagnostics enabled")
            .snapshot()
    }

    /// Builds an active port whose wake target records notifications and can
    /// re-enter the endpoint, plus the backend the guest device would drive.
    fn backend_with_recorder() -> (Arc<PortEndpoint>, Arc<RecordingWakeTarget>, SwitchBackend) {
        let switch = VirtualSwitch::new();
        let wake_target = Arc::new(RecordingWakeTarget::default());
        let port_id = SwitchPortId::new(0, 0, 1);
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let stats = Some(test_port_stats(port_id, mac));
        let endpoint = PortEndpoint::new(port_id, mac, switch.clone(), stats, wake_target.clone());
        *wake_target
            .endpoint
            .lock()
            .expect("wake endpoint slot poisoned") = Some(Arc::downgrade(&endpoint));
        endpoint.activate();
        let backend = SwitchBackend {
            endpoint: endpoint.clone(),
            switch,
        };
        (endpoint, wake_target, backend)
    }

    #[test]
    fn rx_queue_notify_with_empty_ingress_does_not_wake() {
        let (_endpoint, wake_target, backend) = backend_with_recorder();

        backend.rx_queue_notified();

        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 0);
        let snapshot = port_snapshot(&_endpoint);
        assert_eq!(snapshot.wake.rx_kick_idle, 1);
        assert_eq!(snapshot.wake.rx_kick_wake, 0);
        assert_eq!(snapshot.wake.wake_notifications, 0);
    }

    #[test]
    fn rx_queue_notify_with_retained_frame_wakes_once_and_keeps_frame_in_order() {
        let (endpoint, wake_target, backend) = backend_with_recorder();
        assert!(endpoint.deliver_ingress(&[0xde, 0xad, 0xbe, 0xef]));

        // One RX queue notify edge wakes exactly once: the count is per call,
        // not an artificial de-duplication of repeated kicks.
        backend.rx_queue_notified();

        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);
        let snapshot = port_snapshot(&endpoint);
        assert_eq!(snapshot.wake.rx_queue_notify_calls, 1);
        assert_eq!(snapshot.wake.rx_kick_wake, 1);
        assert_eq!(snapshot.wake.wake_notify_ok, 1);
        // The edge only re-publishes the poll request; `poll_dma` stays the
        // sole consumer and still sees the retained frame first.
        let frame = endpoint.pop_ingress().expect("frame remains queued");
        assert_eq!(frame.as_slice(), &[0xde, 0xad, 0xbe, 0xef]);
        endpoint.complete_ingress(frame.len());

        // Once the frame is consumed, the ingress is empty again and a further
        // idle kick must not wake the VM.
        backend.rx_queue_notified();
        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);
        let snapshot = port_snapshot(&endpoint);
        assert_eq!(snapshot.wake.rx_queue_notify_calls, 2);
        assert_eq!(snapshot.wake.rx_kick_idle, 1);
        assert_eq!(snapshot.wake.wake_notify_ok, 1);
    }

    #[test]
    fn rx_queue_notify_releases_ingress_lock_before_waking() {
        let (endpoint, wake_target, backend) = backend_with_recorder();
        assert!(endpoint.deliver_ingress(&[0x01, 0x02, 0x03, 0x04]));

        backend.rx_queue_notified();

        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);
        assert!(
            wake_target
                .ingress_lock_free_in_notify
                .load(Ordering::Acquire),
            "WakeTarget::notify re-entered the endpoint, so the ingress lock must already be free"
        );
    }

    #[test]
    fn ingress_frame_limit_counts_in_flight_and_requeued_frame() {
        let (endpoint, _wake_target, _backend) = backend_with_recorder();
        for index in 0..INGRESS_CAPACITY {
            assert!(endpoint.deliver_ingress(&[(index & 0xff) as u8]));
        }
        assert!(!endpoint.deliver_ingress(&[0xff]));

        let first = endpoint.pop_ingress().expect("first frame is queued");
        assert_eq!(first.as_slice(), &[0]);
        assert!(endpoint.pop_ingress().is_none());
        assert!(!endpoint.deliver_ingress(&[0xff]));
        endpoint.requeue_ingress(first);
        assert!(!endpoint.deliver_ingress(&[0xff]));

        let first = endpoint.pop_ingress().expect("requeued frame is first");
        assert_eq!(first.as_slice(), &[0]);
        endpoint.complete_ingress(first.len());
        assert!(endpoint.has_pending_ingress());
        assert!(endpoint.deliver_ingress(&[0xff]));

        let snapshot = port_snapshot(&endpoint);
        assert_eq!(
            snapshot.rx.ingress_accepted.frames,
            (INGRESS_CAPACITY + 1) as u64
        );
        assert_eq!(snapshot.rx.ingress_frame_limit_drop.frames, 3);
        assert_eq!(snapshot.rx.ingress_frame_limit_drop.bytes, 3);
    }

    #[test]
    fn ingress_byte_limit_counts_in_flight_and_requeued_frame() {
        let (endpoint, _wake_target, _backend) = backend_with_recorder();
        let frame = std::vec![0x5a; MAX_FRAME_SIZE];
        let frame_count = INGRESS_MAX_BYTES / MAX_FRAME_SIZE;
        for _ in 0..frame_count {
            assert!(endpoint.deliver_ingress(&frame));
        }
        assert!(!endpoint.deliver_ingress(&[0x01]));

        let in_flight = endpoint.pop_ingress().expect("full frame is queued");
        assert!(!endpoint.deliver_ingress(&[0x01]));
        endpoint.requeue_ingress(in_flight);
        assert!(!endpoint.deliver_ingress(&[0x01]));

        let in_flight = endpoint.pop_ingress().expect("full frame is first");
        endpoint.complete_ingress(in_flight.len());
        assert!(endpoint.deliver_ingress(&[0x01]));
        for _ in 1..frame_count {
            let frame = endpoint.pop_ingress().expect("full frame remains queued");
            assert_eq!(frame.len(), MAX_FRAME_SIZE);
            endpoint.complete_ingress(frame.len());
        }
        let next = endpoint.pop_ingress().expect("released byte is reusable");
        assert_eq!(next.as_slice(), &[0x01]);
        endpoint.complete_ingress(next.len());

        let snapshot = port_snapshot(&endpoint);
        assert_eq!(
            snapshot.rx.ingress_accepted.frames,
            (frame_count + 1) as u64
        );
        assert_eq!(
            snapshot.rx.ingress_accepted.bytes,
            (frame_count * MAX_FRAME_SIZE + 1) as u64
        );
        assert_eq!(snapshot.rx.ingress_byte_limit_drop.frames, 3);
        assert_eq!(snapshot.rx.ingress_byte_limit_drop.bytes, 3);
    }

    #[test]
    fn last_frame_kick_while_in_flight_requests_retry() {
        let (endpoint, wake_target, backend) = backend_with_recorder();
        assert!(endpoint.deliver_ingress(&[0xaa]));

        let frame = endpoint.pop_ingress().expect("last frame is queued");
        backend.rx_queue_notified();
        backend.rx_queue_notified();
        let snapshot = port_snapshot(&endpoint);
        assert_eq!(snapshot.wake.rx_kick_deferred, 1);
        assert_eq!(snapshot.wake.rx_kick_coalesced, 1);
        assert_eq!(snapshot.wake.wake_notifications, 0);

        // An in-flight kick is coalesced with the frame instead of waking an
        // overlapping poll.
        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 0);
        endpoint.requeue_ingress(frame);
        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);
        assert_eq!(port_snapshot(&endpoint).wake.wake_notify_ok, 1);
        assert!(
            wake_target
                .ingress_lock_free_in_notify
                .load(Ordering::Acquire)
        );
        let retried = endpoint
            .pop_ingress()
            .expect("a follow-up poll sees the requeued frame");
        assert_eq!(retried.as_slice(), &[0xaa]);
        endpoint.complete_ingress(retried.len());
        backend.rx_queue_notified();
        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);
        let snapshot = port_snapshot(&endpoint);
        assert_eq!(snapshot.wake.rx_kick_idle, 1);
        assert_eq!(snapshot.wake.wake_notify_ok, 1);
    }

    #[test]
    fn concurrent_poll_cannot_overtake_in_flight_frame() {
        let (endpoint, wake_target, backend) = backend_with_recorder();
        assert!(endpoint.deliver_ingress(&[0x10]));
        assert!(endpoint.deliver_ingress(&[0x20]));

        let first = endpoint.pop_ingress().expect("first frame is queued");
        assert_eq!(first.as_slice(), &[0x10]);
        assert!(endpoint.pop_ingress().is_none());

        backend.rx_queue_notified();
        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 0);
        endpoint.requeue_ingress(first);
        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);

        let first = endpoint.pop_ingress().expect("first frame remains first");
        assert_eq!(first.as_slice(), &[0x10]);
        endpoint.complete_ingress(first.len());
        let second = endpoint.pop_ingress().expect("second frame follows");
        assert_eq!(second.as_slice(), &[0x20]);
        endpoint.complete_ingress(second.len());
    }

    #[test]
    fn disabled_port_preserves_wake_path_without_diagnostic_counters() {
        let switch = VirtualSwitch::new();
        let wake_target = Arc::new(RecordingWakeTarget::default());
        let endpoint = PortEndpoint::new(
            SwitchPortId::new(6, 0, 0),
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x66],
            switch.clone(),
            None,
            wake_target.clone(),
        );
        *wake_target
            .endpoint
            .lock()
            .expect("wake endpoint slot poisoned") = Some(Arc::downgrade(&endpoint));
        endpoint.activate();
        assert!(endpoint.deliver_ingress(&[0x01]));

        let backend = SwitchBackend {
            endpoint: endpoint.clone(),
            switch,
        };
        backend.rx_queue_notified();

        assert_eq!(wake_target.notifications.load(Ordering::Acquire), 1);
        assert!(endpoint.stats().is_none());
    }

    #[test]
    fn inactive_ingress_is_not_counted_as_capacity_backpressure() {
        let (endpoint, _wake_target, _backend) = backend_with_recorder();
        endpoint.active.store(false, Ordering::Release);

        assert!(!endpoint.deliver_ingress(&[0x01]));

        let snapshot = port_snapshot(&endpoint);
        assert_eq!(
            snapshot.rx.ingress_inactive_drop,
            VirtioNetFrameCounters {
                frames: 1,
                bytes: 1
            }
        );
        assert_eq!(snapshot.rx.ingress_frame_limit_drop.frames, 0);
        assert_eq!(snapshot.rx.ingress_byte_limit_drop.frames, 0);
    }

    #[test]
    fn switch_backend_records_switch_drop_stage_and_preserves_drop_semantics() {
        let switch = VirtualSwitch::new();
        let port_id = SwitchPortId::new(5, 0, 0);
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x55];
        let stats = Some(test_port_stats(port_id, mac));
        let endpoint = PortEndpoint::new(
            port_id,
            mac,
            switch.clone(),
            stats,
            Arc::new(RecordingWakeTarget::default()),
        );
        let _registration = switch
            .register_owned(endpoint.clone())
            .expect("register test port");
        endpoint.activate();
        let backend = SwitchBackend {
            endpoint: endpoint.clone(),
            switch,
        };

        // The device model treats switch drops as completed transmissions; the
        // backend must preserve that result while exposing the exact drop stage.
        backend
            .transmit(&[0xde, 0xad])
            .expect("drop is not an error");
        let snapshot = port_snapshot(&endpoint);
        assert_eq!(
            snapshot.tx.l2,
            VirtioNetFrameCounters {
                frames: 1,
                bytes: 2
            }
        );
        assert_eq!(
            snapshot.tx.switch_drop_undersize,
            VirtioNetFrameCounters {
                frames: 1,
                bytes: 2
            }
        );
        assert_eq!(snapshot.tx.switch_forwarded.frames, 0);
        assert_eq!(snapshot.tx.switch_forward_calls, 1);
        assert_eq!(snapshot.tx.switch_lock_samples, 0);
        assert_eq!(snapshot.tx.switch_ingress_allocations, 0);
        assert_eq!(snapshot.tx.switch_ingress_copied_bytes, 0);

        let spoofed = [0xff; 14];
        backend.transmit(&spoofed).expect("drop is not an error");
        let snapshot = port_snapshot(&endpoint);
        assert_eq!(
            snapshot.tx.l2,
            VirtioNetFrameCounters {
                frames: 2,
                bytes: 16
            }
        );
        assert_eq!(
            snapshot.tx.switch_drop_source_mac,
            VirtioNetFrameCounters {
                frames: 1,
                bytes: 14
            }
        );
        assert_eq!(snapshot.tx.switch_forward_calls, 2);
        assert_eq!(snapshot.tx.switch_lock_samples, 1);
        assert_eq!(snapshot.tx.switch_ingress_allocations, 0);
        assert_eq!(snapshot.tx.switch_ingress_copied_bytes, 0);
    }

    #[test]
    fn switch_backend_attributes_target_ingress_work_to_source_port() {
        let switch = VirtualSwitch::new();
        let source_id = SwitchPortId::new(11, 0, 0);
        let source_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x11];
        let target_id = SwitchPortId::new(12, 0, 0);
        let target_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x12];

        let source = PortEndpoint::new(
            source_id,
            source_mac,
            switch.clone(),
            Some(test_port_stats(source_id, source_mac)),
            Arc::new(RecordingWakeTarget::default()),
        );
        // The source observer still measures this target's realized ingress
        // buffer work even when the target port itself is not diagnostic.
        let target = PortEndpoint::new(
            target_id,
            target_mac,
            switch.clone(),
            None,
            Arc::new(RecordingWakeTarget::default()),
        );
        let _source_registration = switch
            .register_owned(source.clone())
            .expect("register source port");
        let _target_registration = switch
            .register_owned(target.clone())
            .expect("register target port");
        source.activate();
        target.activate();
        let backend = SwitchBackend {
            endpoint: source.clone(),
            switch,
        };

        let mut frame = target_mac.to_vec();
        frame.extend_from_slice(&source_mac);
        frame.extend_from_slice(&[0x08, 0x00, 0xde, 0xad]);
        backend
            .transmit(&frame)
            .expect("known unicast forwards to the target");

        let snapshot = port_snapshot(&source);
        assert_eq!(snapshot.tx.switch_forward_calls, 1);
        assert_eq!(snapshot.tx.switch_lock_samples, 1);
        assert_eq!(snapshot.tx.switch_ingress_allocations, 1);
        assert_eq!(snapshot.tx.switch_ingress_copied_bytes, frame.len() as u64);
        assert_eq!(snapshot.tx.switch_forwarded.frames, 1);

        let delivered = target
            .pop_ingress()
            .expect("target ingress holds the forwarded frame");
        assert_eq!(delivered, frame);
        target.complete_ingress(delivered.len());
    }

    struct CopyDeviceContext {
        deny_read: bool,
    }

    impl DeviceContext for CopyDeviceContext {
        fn device_id(&self) -> axdevice_base::DeviceId {
            axdevice_base::DeviceId::new(0)
        }

        fn read_guest_memory(
            &mut self,
            _grant: &DmaGrant,
            _addr: GuestPhysAddr,
            _data: &mut [u8],
        ) -> Result<(), DeviceError> {
            if self.deny_read {
                Err(DeviceError::NotFound)
            } else {
                Ok(())
            }
        }

        fn write_guest_memory(
            &mut self,
            _grant: &DmaGrant,
            _addr: GuestPhysAddr,
            _data: &[u8],
        ) -> Result<(), DeviceError> {
            Ok(())
        }
    }

    #[test]
    fn device_memory_copy_counter_records_only_successful_bytes() {
        let counters = test_port_stats(
            SwitchPortId::new(0, 0, 1),
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x99],
        );
        let grant = DmaGrant::new();
        let mut context = CopyDeviceContext { deny_read: true };

        {
            let mut memory = ScopedDeviceMemory::new(&mut context, &grant, Some(counters.as_ref()));
            let mut output = [0u8; 3];
            assert!(
                memory
                    .read(GuestPhysAddr::from(0x1000), &mut output)
                    .is_err()
            );
            memory
                .write(GuestPhysAddr::from(0x2000), &[0u8; 7])
                .expect("write copy succeeds");
            counters.record_mmio_copies(memory.finish().expect("diagnostics enabled"));
        }

        context.deny_read = false;
        {
            let mut memory = ScopedDeviceMemory::new(&mut context, &grant, Some(counters.as_ref()));
            let mut output = [0u8; 5];
            memory
                .read(GuestPhysAddr::from(0x3000), &mut output)
                .expect("read copy succeeds");
            counters.record_mmio_copies(memory.finish().expect("diagnostics enabled"));
        }

        let copies = counters.snapshot().copies;
        assert_eq!(copies.mmio_read_bytes, 5);
        assert_eq!(copies.mmio_write_bytes, 7);
        assert_eq!(copies.poll_read_bytes, 0);
        assert_eq!(copies.poll_write_bytes, 0);
        assert_eq!(copies.read_calls, 2);
        assert_eq!(copies.write_calls, 1);
    }

    #[test]
    fn auto_mac_is_nonzero_local_unicast() {
        for index in [0u32, 1, 0x00_00ff, 0x00_ffff, 0x41_5859, AUTO_MAC_RANGE - 1] {
            let mac = auto_guest_mac(index);
            assert!(
                is_local_unicast_mac(mac),
                "auto MAC {mac:02x?} must be a valid nonzero local unicast address"
            );
            assert_eq!(&mac[..3], &AUTO_MAC_PREFIX);
        }
    }

    #[test]
    fn auto_mac_search_skips_host_and_live_guest_addresses() {
        let mut host = BTreeSet::new();
        host.insert(auto_guest_mac(0));
        host.insert(auto_guest_mac(2));
        let mut guest = BTreeSet::new();
        guest.insert(auto_guest_mac(1));

        // 0 is host-owned, 1 is owned by a live guest and 2 is host-owned, so
        // the first free slot is index 3.
        assert_eq!(next_free_auto_mac_index(0, &host, &guest), Some(3));
    }

    #[test]
    fn consecutive_auto_assignments_do_not_repeat() {
        let host = BTreeSet::new();
        let mut guest = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut start = 0u32;
        for _ in 0..64 {
            let index = next_free_auto_mac_index(start, &host, &guest).expect("range is not full");
            let mac = auto_guest_mac(index);
            assert!(seen.insert(mac), "auto MAC {mac:02x?} was assigned twice");
            guest.insert(mac);
            start = index + 1;
        }
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn auto_mac_search_wraps_within_the_managed_range() {
        let host = BTreeSet::new();
        let mut guest = BTreeSet::new();
        // Occupy the tail so a search that starts at the last slot wraps to base.
        guest.insert(auto_guest_mac(AUTO_MAC_RANGE - 1));
        assert_eq!(
            next_free_auto_mac_index(AUTO_MAC_RANGE - 1, &host, &guest),
            Some(0)
        );
    }

    #[test]
    fn released_auto_mac_is_reusable() {
        let host = BTreeSet::new();
        let mut guest = BTreeSet::new();
        let first = auto_guest_mac(next_free_auto_mac_index(0, &host, &guest).unwrap());
        guest.insert(first);
        let second = auto_guest_mac(next_free_auto_mac_index(1, &host, &guest).unwrap());
        assert_ne!(first, second);

        // Once the first port is torn down its slot is the lowest free one again.
        guest.remove(&first);
        let reused = auto_guest_mac(next_free_auto_mac_index(0, &host, &guest).unwrap());
        assert_eq!(reused, first);
    }

    #[test]
    fn explicit_reservation_rejects_duplicates_and_releases_on_drop() {
        // Outside the auto range so this test cannot race the auto allocator.
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let first = reserve_guest_mac(mac).expect("a fresh explicit MAC reserves");
        assert!(matches!(
            reserve_guest_mac(mac),
            Err(GuestMacReservationError::Duplicate(_))
        ));

        drop(first);
        let again = reserve_guest_mac(mac).expect("a released MAC reserves again");
        drop(again);
    }

    #[test]
    fn concurrent_auto_reservations_are_unique() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 32;

        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                std::thread::spawn(|| {
                    let mut held = Vec::new();
                    for _ in 0..PER_THREAD {
                        held.push(
                            reserve_auto_guest_mac().expect("the auto MAC range is not full"),
                        );
                    }
                    held
                })
            })
            .collect();

        let mut reservations = Vec::new();
        for handle in handles {
            reservations.extend(handle.join().expect("auto reservation thread panicked"));
        }

        let macs: BTreeSet<_> = reservations.iter().map(|held| held.mac).collect();
        assert_eq!(
            macs.len(),
            THREADS * PER_THREAD,
            "concurrent auto reservations must never share an address"
        );
        assert!(macs.iter().all(|mac| is_local_unicast_mac(*mac)));

        // Dropping the guards releases every slot for later tests.
        drop(reservations);
    }
}
