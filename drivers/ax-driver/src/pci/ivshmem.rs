//! ivshmem PCI function discovery and endpoint handoff.
//!
//! BAR addresses are handed to the caller unchanged as guest CPU-physical
//! ranges, matching the identity-mapped PCI aperture assumed by
//! [`PciIrqLease`]. Non-identity bus-to-CPU translations are out of scope.

extern crate alloc;

use alloc::{format, string::String};
use core::ops::Range;

use pcie::{Bar, CommandRegister, Endpoint, PciCapability};
use rdrive::{
    DriverGeneric,
    probe::{
        OnProbeError,
        pci::{FnOnProbe, ProbePci},
    },
};

use super::PciIrqLease;

const VENDOR_ID: u16 = 0x1af4;
const DEVICE_ID: u16 = 0x1110;
// One vendor-specific PCI class carries every cache profile. Revision 3 pairs
// with AxVisor transport capability version 2, whose `protocol` field alone
// selects the BAR2 cache policy; revisions 1 and 2 encoded that policy in the
// revision number and are not admitted.
const IVSHMEM_CLASS_CODE: u32 = 0xff00_0000;
const IVSHMEM_REVISION: u32 = 3;
const IVSHMEM_CLASS_REVISION: u32 = IVSHMEM_CLASS_CODE | IVSHMEM_REVISION;
const AXVISOR_CAPABILITY_ID: u8 = 0x09;
const AXVISOR_CAPABILITY_LENGTH: u8 = 36;
const AXVISOR_CAPABILITY_VERSION: u8 = 2;
const AXVISOR_CAPABILITY_MAGIC: u32 = 0x5649_5841; // "AXIV"
const AXVISOR_TRANSPORT_PROTOCOL_NC: u16 = 0x4000;
const AXVISOR_TRANSPORT_PROTOCOL_WB: u16 = 0x4001;
const AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH: u32 = 1 << 0;
const AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES: u32 = 1 << 1;
const AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP: u32 = 1 << 2;
/// Feature bits every conforming transport must publish.
const AXVISOR_TRANSPORT_REQUIRED_FEATURES: u32 =
    AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP;
const MAX_PEERS_LIMIT: u32 = 100;
/// Smallest owner-output share each remote peer lane must reserve: the two-page
/// Message V1 channel plus its first payload page.
const MESSAGE_LANE_MIN_STRIDE: u64 = 8 * 1024;
/// BAR0 event bit set when a peer rings this endpoint's doorbell.
pub const EVENT_STATUS_DOORBELL: u32 = 1 << 0;
/// BAR0 event bit set when a peer publishes a different slot epoch.
pub const EVENT_STATUS_PEER_EPOCH: u32 = 1 << 1;
/// BAR0-relative base of the write-1-to-clear doorbell source words.
pub const DOORBELL_SOURCE_BITMAP_OFFSET: usize = 0x40;
/// Number of 32-bit words in the doorbell source bitmap (128 peer bits).
pub const DOORBELL_SOURCE_BITMAP_WORDS: usize = 4;
/// BAR2-relative base of the host-owned per-peer reset/detach epoch table.
pub const STATE_EPOCH_OFFSET: u64 = 0x200;
/// Spacing between adjacent peer epoch entries.
pub const STATE_EPOCH_STRIDE: u64 = 8;
const STATE_TABLE_SIZE: u64 = 0x1000;
const REGISTER_BAR: u8 = 0;
const MSIX_BAR: u8 = 1;
const SHARED_BAR: u8 = 2;
const VECTOR_COUNT: u16 = 1;

crate::model_register!(
    name: "ivshmem PCI",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe as FnOnProbe,
    }],
);

/// Cache and shareability policy for the BAR2 CPU-owned RAM alias.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IvshmemBar2Policy {
    /// Existing transport policy: Normal Inner Shareable non-cacheable RAM.
    NormalNonCacheable,
    /// Coherent transport policy: Normal Inner Shareable write-back RAM.
    NormalWriteBackInnerShareable,
}

/// One probed ivshmem function and its disabled MSI-X allocation.
pub struct IvshmemPciEndpoint {
    registers: Range<usize>,
    shared: Range<usize>,
    bar2_policy: IvshmemBar2Policy,
    features: u32,
    state_epoch_offset: usize,
    state_epoch_stride: usize,
    irq: PciIrqLease,
    // Fields drop in declaration order. Tear down MSI-X while memory decode is
    // still enabled, then let the config owner disable the BAR aperture.
    _owner: EndpointOwner,
}

impl IvshmemPciEndpoint {
    /// BAR0 guest CPU-physical range containing the ivshmem registers.
    pub fn registers(&self) -> Range<usize> {
        self.registers.clone()
    }

    /// BAR2 guest CPU-physical range containing the link's shared memory.
    pub fn shared(&self) -> Range<usize> {
        self.shared.clone()
    }

    /// The cache policy selected by the AxVisor transport capability.
    ///
    /// Every CPU alias of [`Self::shared`] must use this policy.
    pub const fn bar2_policy(&self) -> IvshmemBar2Policy {
        self.bar2_policy
    }

    /// Feature bits from the validated AxVisor transport capability.
    pub const fn transport_features(&self) -> u32 {
        self.features
    }

    /// BAR2-relative base of the validated host-owned peer epoch table.
    pub const fn state_epoch_offset(&self) -> usize {
        self.state_epoch_offset
    }

    /// Spacing between the validated host-owned peer epoch entries.
    pub const fn state_epoch_stride(&self) -> usize {
        self.state_epoch_stride
    }

    /// The single MSI-X vector owned by this endpoint, initially disabled.
    pub fn irq(&self) -> &PciIrqLease {
        &self.irq
    }
}

/// Takes the unique probed ivshmem endpoint.
///
/// Returns an error when no endpoint was probed, more than one matched, the
/// sole match was unusable, or the endpoint was already taken.
pub fn take_single_endpoint() -> Result<IvshmemPciEndpoint, OnProbeError> {
    if !rdrive::is_initialized() {
        return Err(OnProbeError::other("rdrive is not initialized"));
    }

    let mut devices = rdrive::get_list::<IvshmemRegistration>();
    match devices.len() {
        0 => Err(OnProbeError::other("ivshmem PCI endpoint was not found")),
        1 => {
            let device = devices.pop().ok_or_else(|| {
                OnProbeError::other("ivshmem PCI registration disappeared during handoff")
            })?;
            device
                .lock()
                .map_err(|error| {
                    OnProbeError::other(format!(
                        "failed to lock ivshmem PCI registration: {error:?}"
                    ))
                })?
                .take_endpoint()
        }
        _ => Err(OnProbeError::other(format!(
            "multiple ivshmem PCI endpoints found: {}",
            devices.len()
        ))),
    }
}

struct IvshmemRegistration {
    state: RegistrationState,
}

enum RegistrationState {
    Available(IvshmemPciEndpoint),
    Rejected(String),
    Taken,
    Duplicate,
}

impl IvshmemRegistration {
    fn new(endpoint: IvshmemPciEndpoint) -> Self {
        Self {
            state: RegistrationState::Available(endpoint),
        }
    }

    fn rejected(reason: String) -> Self {
        Self {
            state: RegistrationState::Rejected(reason),
        }
    }

    fn take_endpoint(&mut self) -> Result<IvshmemPciEndpoint, OnProbeError> {
        match core::mem::replace(&mut self.state, RegistrationState::Taken) {
            RegistrationState::Available(endpoint) => Ok(endpoint),
            RegistrationState::Rejected(reason) => {
                let error = OnProbeError::other(reason.clone());
                self.state = RegistrationState::Rejected(reason);
                Err(error)
            }
            RegistrationState::Taken => Err(OnProbeError::other(
                "ivshmem PCI endpoint was already taken",
            )),
            RegistrationState::Duplicate => {
                self.state = RegistrationState::Duplicate;
                Err(OnProbeError::other(
                    "multiple ivshmem PCI endpoints matched the supported profile",
                ))
            }
        }
    }

    fn mark_duplicate(&mut self) {
        self.state = RegistrationState::Duplicate;
    }
}

impl DriverGeneric for IvshmemRegistration {
    fn name(&self) -> &str {
        "ivshmem PCI endpoint"
    }
}

fn probe(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let endpoint = probe.endpoint();
    if endpoint.vendor_id() != VENDOR_ID || endpoint.device_id() != DEVICE_ID {
        return Err(OnProbeError::NotMatch);
    }

    let class = endpoint.revision_and_class();
    let class_revision = (u32::from(class.base_class) << 24)
        | (u32::from(class.sub_class) << 16)
        | (u32::from(class.interface) << 8)
        | u32::from(class.revision_id);
    let transport = parse_axvisor_transport_capability(endpoint)?;
    let Some(bar2_policy) = admit_profile(class_revision, transport.protocol) else {
        return Err(OnProbeError::other(format!(
            "ivshmem PCI endpoint {} has unsupported class/revision {class_revision:#010x} and \
             AxVisor protocol {:#06x}; expected {IVSHMEM_CLASS_REVISION:#010x} with \
             {AXVISOR_TRANSPORT_PROTOCOL_NC:#06x} or {AXVISOR_TRANSPORT_PROTOCOL_WB:#06x}",
            endpoint.address(),
            transport.protocol
        )));
    };

    if let Some(device) = rdrive::get_one::<IvshmemRegistration>() {
        if let Ok(mut registration) = device.lock() {
            registration.mark_duplicate();
        }
        let reason = "multiple ivshmem PCI endpoints matched the supported profile";
        probe
            .into_platform_device()
            .register(IvshmemRegistration::rejected(reason.into()));
        return Err(OnProbeError::other(reason));
    }

    match configure(&mut probe) {
        Ok((registers, shared, irq)) => {
            let owner = EndpointOwner(probe.take_endpoint());
            probe
                .into_platform_device()
                .register(IvshmemRegistration::new(IvshmemPciEndpoint {
                    registers,
                    shared,
                    bar2_policy,
                    features: transport.features,
                    state_epoch_offset: transport.state_epoch_offset,
                    state_epoch_stride: transport.state_epoch_stride,
                    irq,
                    _owner: owner,
                }));
            Ok(())
        }
        Err(error) => {
            let reason = format!("unusable ivshmem PCI endpoint: {error}");
            probe
                .into_platform_device()
                .register(IvshmemRegistration::rejected(reason.clone()));
            Err(OnProbeError::other(reason))
        }
    }
}

#[derive(Clone, Copy)]
struct ValidatedTransport {
    protocol: u16,
    features: u32,
    state_epoch_offset: usize,
    state_epoch_stride: usize,
}

fn parse_axvisor_transport_capability(
    endpoint: &Endpoint,
) -> Result<ValidatedTransport, OnProbeError> {
    for capability in endpoint.capabilities() {
        let PciCapability::Vendor(address) = capability else {
            continue;
        };
        let offset = address.offset;
        let header = endpoint.read(offset);
        if header as u8 != AXVISOR_CAPABILITY_ID {
            continue;
        }
        let length = (header >> 16) as u8;
        let version = (header >> 24) as u8;
        let malformed = || {
            OnProbeError::other(format!(
                "ivshmem PCI endpoint {} has a malformed AxVisor transport capability at config \
                 offset {offset:#x}",
                endpoint.address()
            ))
        };
        if length != AXVISOR_CAPABILITY_LENGTH || version != AXVISOR_CAPABILITY_VERSION {
            return Err(malformed());
        }
        let magic = endpoint.read(offset + 4);
        let protocol_and_padding = endpoint.read(offset + 8);
        let features = endpoint.read(offset + 12);
        let epoch_offset = endpoint.read(offset + 16);
        let epoch_stride = endpoint.read(offset + 20);
        let common_size = endpoint.read(offset + 24);
        let output_size = endpoint.read(offset + 28);
        let max_peers = endpoint.read(offset + 32);
        if protocol_and_padding >> 16 != 0 {
            return Err(malformed());
        }
        let policy = transport_policy(protocol_and_padding as u16).ok_or_else(|| {
            OnProbeError::other(format!(
                "ivshmem PCI endpoint {} has unknown AxVisor transport protocol {:#06x} at config \
                 offset {offset:#x}",
                endpoint.address(),
                protocol_and_padding as u16
            ))
        })?;
        let peer_geometry_valid =
            peer_geometry_valid(policy, max_peers, common_size, output_size, features);
        let epoch_geometry_valid = state_epoch_range_valid(max_peers, epoch_offset, epoch_stride);
        if magic == AXVISOR_CAPABILITY_MAGIC
            && transport_features_valid(features)
            && epoch_geometry_valid
            && common_size.is_multiple_of(0x1000)
            && output_size != 0
            && output_size.is_multiple_of(0x1000)
            && peer_geometry_valid
        {
            return Ok(ValidatedTransport {
                protocol: protocol_and_padding as u16,
                features,
                state_epoch_offset: epoch_offset as usize,
                state_epoch_stride: epoch_stride as usize,
            });
        }
        return Err(OnProbeError::other(format!(
            "ivshmem PCI endpoint {} has incompatible AxVisor transport capability at config \
             offset {offset:#x}: magic={magic:#010x}, protocol={:#06x}, \
             features={features:#010x}, epoch={epoch_offset:#x}/{epoch_stride:#x}, \
             common={common_size:#x}, output={output_size:#x}, peers={max_peers}",
            endpoint.address(),
            protocol_and_padding as u16
        )));
    }
    Err(OnProbeError::other(format!(
        "ivshmem PCI endpoint {} is missing the AxVisor 0x09 transport capability",
        endpoint.address()
    )))
}

const fn state_epoch_range_valid(max_peers: u32, offset: u32, stride: u32) -> bool {
    // One fixed base serves every peer count: the state entries never exceed
    // 100 u32 words, so 0x200 can never overlap them and clients need no
    // peer-count branch.
    if offset as u64 != STATE_EPOCH_OFFSET || stride as u64 != STATE_EPOCH_STRIDE {
        return false;
    }
    let end = STATE_EPOCH_OFFSET + max_peers as u64 * STATE_EPOCH_STRIDE;
    end <= STATE_TABLE_SIZE
}

const fn transport_features_valid(features: u32) -> bool {
    features & AXVISOR_TRANSPORT_REQUIRED_FEATURES == AXVISOR_TRANSPORT_REQUIRED_FEATURES
}

fn peer_geometry_valid(
    policy: IvshmemBar2Policy,
    max_peers: u32,
    common_size: u32,
    output_size: u32,
    features: u32,
) -> bool {
    let message_lanes = features & AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES != 0;
    let lane_geometry_valid = matches!(max_peers, 3..=MAX_PEERS_LIMIT)
        && common_size == 0
        && u64::from(max_peers - 1) * MESSAGE_LANE_MIN_STRIDE <= u64::from(output_size);
    match policy {
        IvshmemBar2Policy::NormalNonCacheable if message_lanes => lane_geometry_valid,
        IvshmemBar2Policy::NormalNonCacheable => max_peers == 2,
        IvshmemBar2Policy::NormalWriteBackInnerShareable if message_lanes => lane_geometry_valid,
        IvshmemBar2Policy::NormalWriteBackInnerShareable => max_peers == 2 && common_size == 0,
    }
}

const fn transport_policy(protocol: u16) -> Option<IvshmemBar2Policy> {
    match protocol {
        AXVISOR_TRANSPORT_PROTOCOL_NC => Some(IvshmemBar2Policy::NormalNonCacheable),
        AXVISOR_TRANSPORT_PROTOCOL_WB => Some(IvshmemBar2Policy::NormalWriteBackInnerShareable),
        _ => None,
    }
}

/// Returns the BAR2 policy of an admitted profile.
///
/// Revision 3 is the only admitted revision, and the capability protocol alone
/// selects the policy; an unknown protocol is never a policy guess.
const fn admit_profile(class_revision: u32, protocol: u16) -> Option<IvshmemBar2Policy> {
    if class_revision != IVSHMEM_CLASS_REVISION {
        return None;
    }
    transport_policy(protocol)
}

fn configure(
    probe: &mut ProbePci<'_>,
) -> Result<(Range<usize>, Range<usize>, PciIrqLease), OnProbeError> {
    let endpoint = probe.endpoint();
    let registers = memory_bar(endpoint, REGISTER_BAR, false, "BAR0")?;
    let msix = memory_bar(endpoint, MSIX_BAR, false, "BAR1")?;
    let shared = memory_bar(endpoint, SHARED_BAR, true, "BAR2")?;
    ensure_nonoverlapping_bars(&registers, &msix, &shared)?;

    let table = endpoint.msix_table_info().map_err(|error| {
        OnProbeError::other(format!(
            "ivshmem PCI endpoint {} has no valid MSI-X table: {error}",
            endpoint.address()
        ))
    })?;
    if table.bar != MSIX_BAR || table.pba_bar != MSIX_BAR {
        return Err(OnProbeError::other(format!(
            "ivshmem PCI endpoint {} uses MSI-X table BAR{} and PBA BAR{}, expected BAR{}",
            endpoint.address(),
            table.bar,
            table.pba_bar,
            MSIX_BAR
        )));
    }
    validate_msix_extents(endpoint, &msix, table)?;

    probe.endpoint_mut().update_command(|mut command| {
        command.remove(CommandRegister::IO_ENABLE | CommandRegister::BUS_MASTER_ENABLE);
        command.insert(CommandRegister::MEMORY_ENABLE | CommandRegister::INTERRUPT_DISABLE);
        command
    });

    let info = probe.info();
    let irq = match PciIrqLease::allocate(probe.endpoint_mut(), info, VECTOR_COUNT) {
        Ok(irq) => irq,
        Err(error) => {
            disable_memory_decoding(probe.endpoint_mut());
            return Err(error);
        }
    };

    Ok((registers, shared, irq))
}

struct EndpointOwner(Endpoint);

impl Drop for EndpointOwner {
    fn drop(&mut self) {
        disable_memory_decoding(&mut self.0);
    }
}

fn disable_memory_decoding(endpoint: &mut Endpoint) {
    endpoint.update_command(|mut command| {
        command.remove(CommandRegister::MEMORY_ENABLE | CommandRegister::BUS_MASTER_ENABLE);
        command
    });
}

fn ensure_nonoverlapping_bars(
    registers: &Range<usize>,
    msix: &Range<usize>,
    shared: &Range<usize>,
) -> Result<(), OnProbeError> {
    let bars = [("BAR0", registers), ("BAR1", msix), ("BAR2", shared)];
    for (index, (name, range)) in bars.iter().copied().enumerate() {
        for (other_name, other) in bars[index + 1..].iter().copied() {
            if ranges_overlap(range, other) {
                return Err(OnProbeError::other(format!(
                    "ivshmem {name} overlaps {other_name} in the PCI BAR aperture"
                )));
            }
        }
    }
    Ok(())
}

fn validate_msix_extents(
    endpoint: &Endpoint,
    msix_bar: &Range<usize>,
    table: pcie::MsixTableInfo,
) -> Result<(), OnProbeError> {
    if table.entries == 0 {
        return Err(OnProbeError::other("ivshmem MSI-X table has no entries"));
    }

    let table_range = table.table_range(msix_bar.clone()).map_err(|error| {
        OnProbeError::other(format!(
            "ivshmem PCI endpoint {} MSI-X table is outside BAR{}: {error}",
            endpoint.address(),
            MSIX_BAR
        ))
    })?;
    let pba_len = usize::from(table.entries).div_ceil(8);
    let pba_start = msix_bar
        .start
        .checked_add(table.pba_offset)
        .ok_or_else(|| OnProbeError::other("ivshmem MSI-X PBA offset overflows usize"))?;
    let pba_end = pba_start
        .checked_add(pba_len)
        .ok_or_else(|| OnProbeError::other("ivshmem MSI-X PBA range overflows usize"))?;
    if pba_end > msix_bar.end {
        return Err(OnProbeError::other(format!(
            "ivshmem PCI endpoint {} MSI-X PBA is outside BAR{}",
            endpoint.address(),
            MSIX_BAR
        )));
    }
    let pba = pba_start..pba_end;
    if ranges_overlap(&table_range, &pba) {
        return Err(OnProbeError::other(format!(
            "ivshmem PCI endpoint {} MSI-X table overlaps its PBA",
            endpoint.address()
        )));
    }
    Ok(())
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn memory_bar(
    endpoint: &Endpoint,
    index: u8,
    prefetchable: bool,
    name: &str,
) -> Result<Range<usize>, OnProbeError> {
    let bar = endpoint
        .bar(index)
        .ok_or_else(|| OnProbeError::other(format!("ivshmem {name} is absent")))?;
    let (address, size, actual_prefetchable) = match bar {
        Bar::Memory32 {
            address,
            size,
            prefetchable,
        } => (u64::from(address), u64::from(size), prefetchable),
        Bar::Memory64 {
            address,
            size,
            prefetchable,
        } => (address, size, prefetchable),
        Bar::Io { .. } => {
            return Err(OnProbeError::other(format!(
                "ivshmem {name} is not a memory BAR"
            )));
        }
    };
    if actual_prefetchable != prefetchable {
        return Err(OnProbeError::other(format!(
            "ivshmem {name} prefetchable attribute does not match the profile"
        )));
    }

    let start = usize::try_from(address)
        .map_err(|_| OnProbeError::other(format!("ivshmem {name} address exceeds usize")))?;
    let size = usize::try_from(size)
        .map_err(|_| OnProbeError::other(format!("ivshmem {name} size exceeds usize")))?;
    if start == 0 || size == 0 || !start.is_multiple_of(size) {
        return Err(OnProbeError::other(format!(
            "ivshmem {name} is not an assigned, naturally aligned memory BAR"
        )));
    }
    let end = start
        .checked_add(size)
        .ok_or_else(|| OnProbeError::other(format!("ivshmem {name} range overflows usize")))?;
    Ok(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_revision_three_is_admitted_and_the_protocol_selects_the_policy() {
        assert_eq!(AXVISOR_CAPABILITY_VERSION, 2);
        assert_eq!(IVSHMEM_CLASS_REVISION, 0xff00_0003);
        assert_eq!(
            admit_profile(IVSHMEM_CLASS_REVISION, AXVISOR_TRANSPORT_PROTOCOL_NC),
            Some(IvshmemBar2Policy::NormalNonCacheable)
        );
        assert_eq!(
            admit_profile(IVSHMEM_CLASS_REVISION, AXVISOR_TRANSPORT_PROTOCOL_WB),
            Some(IvshmemBar2Policy::NormalWriteBackInnerShareable)
        );
        // The retired revision-per-policy profiles are rejected in either
        // protocol, and an unknown protocol is never a policy guess.
        assert_eq!(
            admit_profile(IVSHMEM_CLASS_CODE | 1, AXVISOR_TRANSPORT_PROTOCOL_NC),
            None
        );
        assert_eq!(
            admit_profile(IVSHMEM_CLASS_CODE | 2, AXVISOR_TRANSPORT_PROTOCOL_WB),
            None
        );
        assert_eq!(
            admit_profile(IVSHMEM_CLASS_CODE | 2, AXVISOR_TRANSPORT_PROTOCOL_NC),
            None
        );
        assert_eq!(admit_profile(IVSHMEM_CLASS_REVISION, 0x4002), None);
        assert_eq!(
            admit_profile(IVSHMEM_CLASS_CODE, AXVISOR_TRANSPORT_PROTOCOL_NC),
            None
        );
        assert_eq!(
            admit_profile(
                IVSHMEM_CLASS_REVISION | 0x80_0000,
                AXVISOR_TRANSPORT_PROTOCOL_WB
            ),
            None
        );
    }

    #[test]
    fn mandatory_features_need_peer_epoch_and_doorbell_bitmap() {
        assert!(transport_features_valid(
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
        ));
        assert!(transport_features_valid(
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH
                | AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
                | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
        ));
        assert!(!transport_features_valid(
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH
        ));
        assert!(!transport_features_valid(
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
        ));
        assert!(!transport_features_valid(0));
    }

    #[test]
    fn peer_geometry_matches_pair_and_message_lane_profiles() {
        assert_eq!(MESSAGE_LANE_MIN_STRIDE, 0x2000);
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            2,
            0,
            0x7000,
            0
        ));
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            2,
            0x1000,
            0x7000,
            0
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            3,
            0,
            0x7000,
            0
        ));
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            3,
            0,
            0x4000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            100,
            0,
            0x1a_0000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            101,
            0,
            0x1a_1000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            2,
            0,
            0x7000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            3,
            0x1000,
            0x6000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalNonCacheable,
            3,
            0,
            0x3000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalWriteBackInnerShareable,
            2,
            0,
            0x7000,
            0
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalWriteBackInnerShareable,
            3,
            0x1000,
            0x4000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalWriteBackInnerShareable,
            3,
            0,
            0x3000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalWriteBackInnerShareable,
            3,
            0,
            0x4000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(peer_geometry_valid(
            IvshmemBar2Policy::NormalWriteBackInnerShareable,
            100,
            0,
            0x1a_0000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
        assert!(!peer_geometry_valid(
            IvshmemBar2Policy::NormalWriteBackInnerShareable,
            2,
            0,
            0x7000,
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        ));
    }

    #[test]
    fn epoch_table_keeps_one_fixed_base_for_every_peer_count() {
        assert_eq!(STATE_EPOCH_OFFSET, 0x200);
        assert_eq!(STATE_EPOCH_STRIDE, 8);
        assert_eq!(EVENT_STATUS_DOORBELL, 1 << 0);
        assert_eq!(EVENT_STATUS_PEER_EPOCH, 1 << 1);
        assert_eq!(DOORBELL_SOURCE_BITMAP_OFFSET, 0x40);
        assert_eq!(DOORBELL_SOURCE_BITMAP_WORDS, 4);

        // Two peers and the largest supported profile share the same base, and
        // the hundredth entry still ends inside the state page.
        assert!(state_epoch_range_valid(2, 0x200, 8));
        assert!(state_epoch_range_valid(100, 0x200, 8));
        // The retired split bases and compact stride are rejected for every
        // peer count, including small profiles that used the old 0x100 base.
        assert!(!state_epoch_range_valid(2, 0x100, 8));
        assert!(!state_epoch_range_valid(100, 0x100, 8));
        assert!(!state_epoch_range_valid(2, 0x200, 16));
        // The epoch table must never leave the first BAR2 page.
        assert!(!state_epoch_range_valid(449, 0x200, 8));
    }
}
