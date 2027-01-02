use core::{
    fmt,
    marker::PhantomData,
    mem::size_of,
    ops::Range,
    ptr::NonNull,
    sync::atomic::{self, AtomicU64, Ordering},
};

use ax_plat::mem::PhysAddr;
use axivshmem::{IVSHMEM_LANE_MAX_PEERS, IVSHMEM_PCI_FEATURE_MESSAGE_LANES, IvshmemLaneLayout};

const ECAM_SIZE: usize = 0x10_0000;
const PCI_DEVICE_COUNT: u8 = 32;
const PCI_FUNCTION_STRIDE: usize = 1 << 15;
const PCI_ID_OFFSET: usize = 0x00;
const PCI_COMMAND_OFFSET: usize = 0x04;
const PCI_STATUS_OFFSET: usize = 0x06;
const PCI_CLASS_REVISION_OFFSET: usize = 0x08;
const PCI_BAR0_OFFSET: usize = 0x10;
const PCI_BAR1_OFFSET: usize = 0x14;
const PCI_BAR2_OFFSET: usize = 0x18;
const PCI_CAPABILITY_POINTER_OFFSET: usize = 0x34;
const PCI_COMMAND_MEMORY_ENABLE: u16 = 1 << 1;
const PCI_STATUS_CAPABILITY_LIST: u16 = 1 << 4;
const PCI_CAPABILITY_ID_VENDOR: u8 = 0x09;
const PCI_CAPABILITY_ID_MSIX: u8 = 0x11;
const PCI_CAPABILITY_LIST_LIMIT: usize = 64;
const PCI_CONFIG_SPACE_SIZE: usize = 0x100;
const PCI_BAR_IO_SPACE: u32 = 1 << 0;
const PCI_BAR_TYPE_MASK: u32 = 0b110;
const PCI_BAR_ADDRESS_MASK: u32 = 0xffff_fff0;

/// BAR0 Event Status bit: a peer doorbell reached this endpoint.
pub const EVENT_STATUS_DOORBELL: u32 = 1 << 0;
/// BAR0 Event Status bit: the peer's published epoch changed.
pub const EVENT_STATUS_PEER_EPOCH: u32 = 1 << 1;

const BAR0_SIZE: usize = 0x1000;
const BAR2_SIZE: usize = 0x1_0000;
const STATE_TABLE_SIZE: usize = 0x1000;
const REGISTER_PEER_ID: usize = 0x00;
const REGISTER_MAX_PEERS: usize = 0x04;
const REGISTER_DOORBELL: usize = 0x0c;
const REGISTER_STATE: usize = 0x10;
const REGISTER_EVENT_STATUS: usize = 0x14;
const REGISTER_COMMON_SIZE: usize = 0x18;
const REGISTER_OUTPUT_SIZE: usize = 0x1c;
const REGISTER_DOORBELL_SOURCE_BITMAP: usize = 0x40;
/// Number of `u32` words in the BAR0 doorbell-source bitmap.
pub const DOORBELL_SOURCE_BITMAP_WORDS: usize = 4;
const OUTPUT_SECTION_BASE: usize = STATE_TABLE_SIZE;
/// BAR2-relative base of the host-owned per-peer reset/detach epoch table.
///
/// The read-only state entries never exceed 100 `u32` words, so one fixed base
/// can never overlap them and no client needs a peer-count branch.
const PEER_EPOCH_OFFSET: usize = 0x200;
const PEER_EPOCH_STRIDE: usize = 8;
const MAX_PROFILE_PEERS: u32 = IVSHMEM_LANE_MAX_PEERS;
const BASELINE_OUTPUT_SIZE: usize = 0x7000;
const BASELINE_MAX_PEERS: u32 = 2;
/// Smallest peer count a message-lane profile may advertise.
const MESSAGE_LANE_MIN_PEERS: u32 = 3;
/// Smallest page-multiple lane stride a message lane may have.
const MESSAGE_LANE_MIN_STRIDE: usize = 8192;
const IVSHMEM_VENDOR_DEVICE: u32 = 0x1110_1af4;
// IVSHMEM transport revision 3. The BAR2 cache policy is selected by the capability
// protocol word alone, so one revision serves both policies.
const IVSHMEM_CLASS_REVISION: u32 = 0xff00_0003;
const AXVISOR_CAPABILITY_LENGTH: u8 = 36;
const AXVISOR_CAPABILITY_VERSION: u8 = 2;
const AXVISOR_CAPABILITY_MAGIC: u32 = 0x5649_5841; // "AXIV"
const AXVISOR_TRANSPORT_PROTOCOL_NC: u16 = 0x4000;
const AXVISOR_TRANSPORT_PROTOCOL_WB: u16 = 0x4001;
const AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH: u32 = 1 << 0;
const AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES: u32 = IVSHMEM_PCI_FEATURE_MESSAGE_LANES;
const AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP: u32 = 1 << 2;
/// Features every client must observe before admitting the endpoint.
const AXVISOR_TRANSPORT_REQUIRED_FEATURES: u32 =
    AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP;
const AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE: usize = 34;
/// Message control (u16), table offset/BIR, and PBA offset/BIR.
const MSIX_CAPABILITY_BODY_SIZE: usize = 10;
/// Lower 11 bits of message control encode `entries - 1`.
const MSIX_TABLE_SIZE_MASK: u16 = 0x07ff;
/// One MSI-X table entry is an address, a data word, and a control word.
const MSIX_TABLE_ENTRY_SIZE: u64 = 16;
/// Bits 2:0 of an MSI-X offset field select the BAR (BIR).
const MSIX_BIR_MASK: u32 = 0b111;
/// BAR1 is the MSI-X table and PBA aperture of this profile.
const MSIX_BAR: u8 = 1;

/// BAR2 layout advertised by one AxVisor ivshmem link profile.
///
/// The first page is the read-only state table, followed by the optional
/// common section and one page-aligned output section per peer. Discovery
/// validates all three sizes against this explicit layout and BAR2 before the
/// device can expose a section. A two-peer profile uses each complete output as
/// one peer channel; a message-lane profile subdivides every output into one
/// channel per remote peer. Those are the only two admitted shapes, so there is
/// no single-peer or lane-less three-peer constructor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemLayout {
    max_peers: u32,
    common_size: usize,
    output_size: usize,
    bar2_size: usize,
    message_lanes: bool,
}

impl IvshmemLayout {
    /// Two-peer baseline with 28 KiB output sections.
    pub const fn two_peer() -> Self {
        Self {
            max_peers: BASELINE_MAX_PEERS,
            common_size: 0,
            output_size: BASELINE_OUTPUT_SIZE,
            bar2_size: BAR2_SIZE,
            message_lanes: false,
        }
    }

    /// Start offset of one peer's output section.
    pub fn output_offset(self, peer: u32) -> Result<usize, IvshmemPciError> {
        self.check_peer(peer)?;
        let peer = usize::try_from(peer).map_err(|_| IvshmemPciError::AccessOutOfRange {
            offset: self.bar2_size,
            width: self.output_size,
            region_size: self.bar2_size,
        })?;
        // Constructors and discovery keep the complete geometry within BAR2,
        // so the peer range check above makes this addition bounded.
        Ok(OUTPUT_SECTION_BASE + self.common_size + peer * self.output_size)
    }

    fn check_peer(self, peer: u32) -> Result<(), IvshmemPciError> {
        if peer >= self.max_peers {
            return Err(IvshmemPciError::PeerOutOfRange {
                peer,
                max_peers: self.max_peers,
            });
        }
        Ok(())
    }

    /// Builds a layout from capability and BAR aperture discovery.
    fn from_advertised(
        max_peers: u32,
        common_size: u32,
        output_size: u32,
        bar2_size: usize,
        message_lanes: bool,
    ) -> Result<Self, IvshmemPciError> {
        let common_size =
            usize::try_from(common_size).map_err(|_| IvshmemPciError::InvalidGeometry {
                common_size,
                output_size,
            })?;
        let output_size =
            usize::try_from(output_size).map_err(|_| IvshmemPciError::InvalidGeometry {
                common_size: common_size as u32,
                output_size,
            })?;
        if !(1..=MAX_PROFILE_PEERS).contains(&max_peers)
            || output_size == 0
            || !common_size.is_multiple_of(STATE_TABLE_SIZE)
            || !output_size.is_multiple_of(STATE_TABLE_SIZE)
            || message_lanes && (max_peers < MESSAGE_LANE_MIN_PEERS || common_size != 0)
        {
            return Err(IvshmemPciError::InvalidGeometry {
                common_size: common_size as u32,
                output_size: output_size as u32,
            });
        }
        let layout = Self {
            max_peers,
            common_size,
            output_size,
            bar2_size,
            message_lanes,
        };
        layout.validate_extent()?;
        if message_lanes {
            layout.lane_layout()?;
        }
        Ok(layout)
    }

    /// Replaces the expected geometry with the validated values advertised by
    /// BAR0. The configured profile remains an explicit compatibility
    /// requirement rather than a source of guessed section boundaries.
    fn with_advertised_geometry(
        self,
        max_peers: u32,
        common_size: u32,
        output_size: u32,
    ) -> Result<Self, IvshmemPciError> {
        let advertised_common_size = common_size;
        let advertised_output_size = output_size;
        let invalid = || IvshmemPciError::InvalidGeometry {
            common_size: advertised_common_size,
            output_size: advertised_output_size,
        };
        let common_size =
            usize::try_from(common_size).map_err(|_| IvshmemPciError::InvalidGeometry {
                common_size,
                output_size,
            })?;
        let output_size = usize::try_from(output_size).map_err(|_| invalid())?;
        if output_size == 0
            || !common_size.is_multiple_of(STATE_TABLE_SIZE)
            || !output_size.is_multiple_of(STATE_TABLE_SIZE)
            || common_size != self.common_size
            || output_size != self.output_size
        {
            return Err(invalid());
        }
        if max_peers != self.max_peers {
            return Err(IvshmemPciError::PeerCountMismatch {
                advertised: max_peers,
                configured: self.max_peers,
            });
        }
        self.validate_extent()
    }

    fn validate_extent(self) -> Result<Self, IvshmemPciError> {
        let max_peers =
            usize::try_from(self.max_peers).map_err(|_| IvshmemPciError::InvalidGeometry {
                common_size: self.common_size as u32,
                output_size: self.output_size as u32,
            })?;
        let section_bytes =
            max_peers
                .checked_mul(self.output_size)
                .ok_or(IvshmemPciError::InvalidGeometry {
                    common_size: self.common_size as u32,
                    output_size: self.output_size as u32,
                })?;
        let end = STATE_TABLE_SIZE
            .checked_add(self.common_size)
            .and_then(|offset| offset.checked_add(section_bytes))
            .ok_or(IvshmemPciError::InvalidGeometry {
                common_size: self.common_size as u32,
                output_size: self.output_size as u32,
            })?;
        if end > self.bar2_size {
            return Err(IvshmemPciError::InvalidGeometry {
                common_size: self.common_size as u32,
                output_size: self.output_size as u32,
            });
        }
        Ok(self)
    }

    /// Returns the validated per-peer lane geometry of a message-lane profile.
    pub(crate) fn lane_layout(self) -> Result<IvshmemLaneLayout, IvshmemPciError> {
        if !self.message_lanes {
            return Err(IvshmemPciError::InvalidLaneLayout);
        }
        IvshmemLaneLayout::new(self.max_peers, self.output_size)
            .map_err(|_| IvshmemPciError::InvalidLaneLayout)
    }

    fn lane_range(self, owner: u32, target: u32) -> Result<Range<usize>, IvshmemPciError> {
        self.check_peer(owner)?;
        self.check_peer(target)?;
        self.lane_layout()?
            .lane_range(owner, target)
            .map_err(|_| IvshmemPciError::InvalidLaneLayout)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Bar2Policy {
    NormalNonCacheable,
    NormalWriteBackInnerShareable,
}

/// Revisions and PCI function identity used for the ivshmem register model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemIdentity {
    device: u8,
    class_revision: u32,
}

impl fmt::Display for IvshmemIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "0000:00:{:02x}.0 {:04x}:{:04x} rev={:02x} class={:06x}",
            self.device,
            IVSHMEM_VENDOR_DEVICE as u16,
            (IVSHMEM_VENDOR_DEVICE >> 16) as u16,
            self.class_revision as u8,
            self.class_revision >> 8,
        )
    }
}

/// One discovered ivshmem function and the mappings owned by it.
///
/// Construction maps ECAM and BAR0 as Device memory. BAR2 uses the Normal
/// mapping selected by the class/revision and transport protocol pair:
/// non-cacheable for the legacy profile, write-back through
/// `ax_mm::iomap_cached` for the coherent profile. The object owns the local
/// mapping handles. Section and output borrows cannot outlive it.
///
/// ArceOS does not currently expose an owner-aware `iounmap` for mappings that
/// may overlap a platform direct map. Dropping this object therefore revokes
/// local Rust access but does not tear down the underlying kernel mapping.
pub struct IvshmemPciDevice {
    _ecam: Mapping,
    registers: Mapping,
    shared: Mapping,
    identity: IvshmemIdentity,
    bar2_bus_address: u32,
    layout: IvshmemLayout,
    peer_id: u32,
    max_peers: u32,
    peer_epoch_offset: usize,
    peer_epoch_stride: usize,
}

impl IvshmemPciDevice {
    /// Discovers the unique ivshmem function on PCI bus zero and maps its
    /// register and shared-memory BARs.
    ///
    /// The FDT must describe exactly one `pci-host-ecam-generic` host with one
    /// aligned bus-zero ECAM window and one non-prefetchable memory32 window.
    /// BAR0 and BAR2 must be assigned, naturally aligned, and contained in
    /// that window. Discovery temporarily disables memory decode to probe each
    /// BAR size, restores the original config dwords, and then enables decode.
    /// The advertised peer count, common size, and output size must all match
    /// `layout`; a zero output size means geometry is unavailable.
    pub fn discover(layout: IvshmemLayout) -> Result<Self, IvshmemPciError> {
        Self::discover_profile(Some(layout))
    }

    /// Discovers the unique ivshmem function and derives its geometry from the
    /// validated AXIV transport capability.
    ///
    /// The message-lane feature bit distinguishes per-target lane outputs from
    /// the legacy whole-output layout. No fixed peer count or output size is
    /// assumed; BAR0 must agree with the capability before any section is
    /// exposed.
    pub fn discover_auto() -> Result<Self, IvshmemPciError> {
        Self::discover_profile(None)
    }

    fn discover_profile(expected: Option<IvshmemLayout>) -> Result<Self, IvshmemPciError> {
        let host = configured_pci_host()?;
        let ecam = Mapping::device(host.ecam_base, ECAM_SIZE, "ECAM")?;
        let mut function = None;
        for device in 0..PCI_DEVICE_COUNT {
            let offset = usize::from(device) * PCI_FUNCTION_STRIDE;
            if ecam.read_u32(offset + PCI_ID_OFFSET)? == IVSHMEM_VENDOR_DEVICE
                && function.replace(device).is_some()
            {
                return Err(IvshmemPciError::AmbiguousEndpoint);
            }
        }
        let device = function.ok_or(IvshmemPciError::EndpointNotFound)?;
        let function_offset = usize::from(device) * PCI_FUNCTION_STRIDE;
        let class_revision = ecam.read_u32(function_offset + PCI_CLASS_REVISION_OFFSET)?;
        if class_revision != IVSHMEM_CLASS_REVISION {
            return Err(IvshmemPciError::ProfileMismatch {
                expected: IVSHMEM_CLASS_REVISION,
                actual: class_revision,
            });
        }
        let capability = read_axvisor_transport_capability(&ecam, function_offset)?
            .ok_or(IvshmemPciError::CapabilityMismatch)?;
        let bar2_policy = transport_policy(capability.protocol)?;
        if !transport_profile_valid(bar2_policy, &capability) {
            return Err(IvshmemPciError::InvalidGeometry {
                common_size: capability.common_size,
                output_size: capability.output_size,
            });
        }
        if let Some(layout) = expected {
            if capability.max_peers != layout.max_peers {
                return Err(IvshmemPciError::PeerCountMismatch {
                    advertised: capability.max_peers,
                    configured: layout.max_peers,
                });
            }
            if capability.common_size as usize != layout.common_size
                || capability.output_size as usize != layout.output_size
                || capability.message_lanes != layout.message_lanes
            {
                return Err(IvshmemPciError::InvalidGeometry {
                    common_size: capability.common_size,
                    output_size: capability.output_size,
                });
            }
        }

        let (bar0_bus_address, bar0_size) =
            probe_memory_bar_size(&ecam, function_offset, PCI_BAR0_OFFSET, 0)?;
        let (_, probed_bar1_size) =
            probe_memory_bar_size(&ecam, function_offset, PCI_BAR1_OFFSET, 1)?;
        let (bar2_bus_address, probed_bar2_size) =
            probe_memory_bar_size(&ecam, function_offset, PCI_BAR2_OFFSET, 2)?;
        expect_bar_size(0, BAR0_SIZE as u64, bar0_size)?;
        let msix = read_msix_capability(&ecam, function_offset)?
            .ok_or(IvshmemPciError::CapabilityMismatch)?;
        validate_msix_extents(msix, probed_bar1_size)?;
        let bar2_size = usize::try_from(probed_bar2_size)
            .map_err(|_| IvshmemPciError::InvalidMemoryBar { bar: 2 })?;
        let layout = match expected {
            Some(layout) => {
                expect_bar_size(2, layout.bar2_size as u64, probed_bar2_size)?;
                layout
            }
            None => IvshmemLayout::from_advertised(
                capability.max_peers,
                capability.common_size,
                capability.output_size,
                bar2_size,
                capability.message_lanes,
            )?,
        };
        let bar0_address = host.bar_cpu_address(bar0_bus_address, BAR0_SIZE, 0)?;
        let bar2_address = host.bar_cpu_address(bar2_bus_address, bar2_size, 2)?;

        let command = ecam.read_u16(function_offset + PCI_COMMAND_OFFSET)?;
        ecam.write_u16(
            function_offset + PCI_COMMAND_OFFSET,
            command | PCI_COMMAND_MEMORY_ENABLE,
        )?;

        let registers = Mapping::device(bar0_address, BAR0_SIZE, "ivshmem BAR0")?;
        let peer_id = registers.read_u32(REGISTER_PEER_ID)?;
        let max_peers = registers.read_u32(REGISTER_MAX_PEERS)?;
        let common_size = registers.read_u32(REGISTER_COMMON_SIZE)?;
        let output_size = registers.read_u32(REGISTER_OUTPUT_SIZE)?;
        let layout = layout.with_advertised_geometry(max_peers, common_size, output_size)?;
        if peer_id >= max_peers {
            return Err(IvshmemPciError::PeerOutOfRange {
                peer: peer_id,
                max_peers,
            });
        }

        // BAR2 is CPU-owned Normal memory, not a Device aperture. Every output,
        // epoch, and state alias is a subrange of this one mapping, so select
        // the same policy for all of them.
        let shared = match bar2_policy {
            Bar2Policy::NormalNonCacheable => {
                Mapping::uncached(bar2_address, layout.bar2_size, "ivshmem BAR2 (NC)")?
            }
            Bar2Policy::NormalWriteBackInnerShareable => {
                Mapping::cached(bar2_address, layout.bar2_size, "ivshmem BAR2 (WB)")?
            }
        };
        Ok(Self {
            _ecam: ecam,
            registers,
            shared,
            identity: IvshmemIdentity {
                device,
                class_revision,
            },
            bar2_bus_address,
            layout,
            peer_id,
            max_peers,
            peer_epoch_offset: capability.epoch_offset as usize,
            peer_epoch_stride: capability.epoch_stride as usize,
        })
    }

    /// Verified PCI function identity.
    pub const fn identity(&self) -> IvshmemIdentity {
        self.identity
    }

    /// This guest's peer slot.
    pub const fn peer_id(&self) -> u32 {
        self.peer_id
    }

    /// Peer count advertised by BAR0 and the configured layout.
    pub const fn max_peers(&self) -> u32 {
        self.max_peers
    }

    /// Configured BAR2 layout.
    pub const fn layout(&self) -> IvshmemLayout {
        self.layout
    }

    /// Whether this profile places one Message V1 channel per remote peer in
    /// each owner output section.
    pub const fn uses_message_lanes(&self) -> bool {
        self.layout.message_lanes
    }

    /// Assigned BAR2 address in PCI memory space.
    pub const fn bar2_bus_address(&self) -> u32 {
        self.bar2_bus_address
    }

    /// Reads the host-published state-table entry for `peer`.
    pub fn state(&self, peer: u32) -> Result<u32, IvshmemPciError> {
        self.layout.check_peer(peer)?;
        let offset = (peer as usize).checked_mul(size_of::<u32>()).ok_or(
            IvshmemPciError::AccessOutOfRange {
                offset: peer as usize,
                width: size_of::<u32>(),
                region_size: STATE_TABLE_SIZE,
            },
        )?;
        self.shared.read_u32(offset)
    }

    /// Observes one host-owned reset/detach epoch with acquire ordering.
    ///
    /// The epoch is in the read-only state page at the validated capability
    /// base `0x200` plus `peer_id * 8`; the base is peer-count independent.
    /// A caller must retain the previous nonzero value and discard stale
    /// Message V1 headers or queued data when it changes.
    pub fn peer_epoch(&self, peer: u32) -> Result<u64, IvshmemPciError> {
        self.layout.check_peer(peer)?;
        let peer_offset = (peer as usize).checked_mul(self.peer_epoch_stride).ok_or(
            IvshmemPciError::AccessOutOfRange {
                offset: self.peer_epoch_offset,
                width: self.peer_epoch_stride,
                region_size: STATE_TABLE_SIZE,
            },
        )?;
        let offset = self.peer_epoch_offset.checked_add(peer_offset).ok_or(
            IvshmemPciError::AccessOutOfRange {
                offset: self.peer_epoch_offset,
                width: self.peer_epoch_stride,
                region_size: STATE_TABLE_SIZE,
            },
        )?;
        let pointer = self
            .shared
            .subrange(offset, size_of::<u64>())?
            .as_ptr()
            .cast::<u64>();
        // SAFETY: the state page is 4 KiB aligned, the ABI offset is 8-byte
        // aligned, subrange checked the eight-byte extent, and the mapping
        // outlives this load. Guests are read-only observers; the host owns
        // publication of the aligned epoch word.
        Ok(u64::from_le(unsafe {
            AtomicU64::from_ptr(pointer).load(Ordering::Acquire)
        }))
    }

    /// Publishes this peer's value through BAR0 State.
    ///
    /// The host copies the value into this peer's readable BAR2 state entry.
    pub fn publish_state(&self, value: u32) -> Result<(), IvshmemPciError> {
        self.registers.write_u32(REGISTER_STATE, value)
    }

    /// Rings `target`'s doorbell with a 16-bit vector.
    ///
    /// This performs a process-wide release fence before the Device register
    /// write, ordering prior BAR2 publications before the doorbell. A vector
    /// outside the device profile is accepted and is a hardware-defined no-op.
    pub fn ring_doorbell(&self, target: u32, vector: u16) -> Result<(), IvshmemPciError> {
        self.layout.check_peer(target)?;
        atomic::fence(Ordering::SeqCst);
        self.registers
            .write_u32(REGISTER_DOORBELL, (target << 16) | u32::from(vector))
    }

    /// Returns the raw BAR0 Event Status bitmap without clearing it.
    ///
    /// [`EVENT_STATUS_DOORBELL`] reports a peer data doorbell and
    /// [`EVENT_STATUS_PEER_EPOCH`] reports a peer epoch change.
    pub fn event_status(&self) -> Result<u32, IvshmemPciError> {
        self.registers.read_u32(REGISTER_EVENT_STATUS)
    }

    /// Clears every Event Status bit set in `events` with write-one-to-clear.
    pub fn acknowledge_events(&self, events: u32) -> Result<(), IvshmemPciError> {
        self.registers.write_u32(REGISTER_EVENT_STATUS, events)
    }

    /// Reads and clears the requested Event Status bits.
    ///
    /// This snapshots the masked bits and writes exactly that snapshot back as
    /// W1C. Callers that need an ISR-side acknowledgement instead can split
    /// [`Self::event_status`] and [`Self::acknowledge_events`] explicitly.
    pub fn take_events(&self, mask: u32) -> Result<u32, IvshmemPciError> {
        let pending = self.event_status()? & mask;
        if pending != 0 {
            self.acknowledge_events(pending)?;
        }
        Ok(pending)
    }

    /// Reads the BAR0 doorbell-source bitmap without clearing it.
    ///
    /// Bit `source % 32` of word `source / 32` is set when peer `source`
    /// delivered a doorbell to this endpoint. The result lets an adapter
    /// attribute wakeups to peers instead of treating one shared vector as an
    /// anonymous hint. Peer ids of `128` and above cannot be represented and
    /// are never reported by this register.
    pub fn doorbell_sources(&self) -> Result<[u32; DOORBELL_SOURCE_BITMAP_WORDS], IvshmemPciError> {
        let mut sources = [0; DOORBELL_SOURCE_BITMAP_WORDS];
        for (index, word) in sources.iter_mut().enumerate() {
            *word = self
                .registers
                .read_u32(REGISTER_DOORBELL_SOURCE_BITMAP + index * size_of::<u32>())?;
        }
        Ok(sources)
    }

    /// Clears the doorbell sources selected in `sources` with write-one-to-clear.
    ///
    /// Only bits set here are retired, so a source that rings again between the
    /// read and this write keeps its new bit set for the next poll. Sources
    /// already cleared are not rewritten.
    pub fn acknowledge_doorbell_sources(
        &self,
        sources: [u32; DOORBELL_SOURCE_BITMAP_WORDS],
    ) -> Result<(), IvshmemPciError> {
        for (index, word) in sources.iter().copied().enumerate() {
            if word == 0 {
                continue;
            }
            self.registers.write_u32(
                REGISTER_DOORBELL_SOURCE_BITMAP + index * size_of::<u32>(),
                word,
            )?;
        }
        Ok(())
    }

    /// Returns this peer's writable BAR2 output section.
    pub fn own_output(&self) -> Result<OutputSection<'_>, IvshmemPciError> {
        self.output(self.peer_id)
    }

    /// Returns one peer's BAR2 output section.
    ///
    /// Read operations work for every in-profile output. Write operations fail
    /// unless `peer` is this guest's own peer slot.
    /// Remote callers must use [`OutputSection::as_const_ptr`]; the mutable
    /// pointer is reserved for the owner selected by [`Self::own_output`].
    pub fn output(&self, peer: u32) -> Result<OutputSection<'_>, IvshmemPciError> {
        let offset = self.layout.output_offset(peer)?;
        self.output_at(offset, peer, self.layout.output_size)
    }

    /// Returns one owner's borrowed lane for traffic to `target`.
    pub(crate) fn lane_output(
        &self,
        owner: u32,
        target: u32,
    ) -> Result<OutputSection<'_>, IvshmemPciError> {
        let lane = self.layout.lane_range(owner, target)?;
        let offset = self
            .layout
            .output_offset(owner)?
            .checked_add(lane.start)
            .ok_or(IvshmemPciError::InvalidLaneLayout)?;
        self.output_at(offset, owner, lane.len())
    }

    fn output_at(
        &self,
        offset: usize,
        peer: u32,
        size: usize,
    ) -> Result<OutputSection<'_>, IvshmemPciError> {
        Ok(OutputSection {
            base: self.shared.subrange(offset, size)?,
            owner: self.peer_id,
            peer,
            size,
            _mapping: PhantomData,
        })
    }
}

/// Borrowed view of one peer's BAR2 output section.
///
/// All offsets are relative to the start of the peer's own section. The view
/// cannot outlive its [`IvshmemPciDevice`]. The raw range is intended for a
/// consumer such as `axivshmem::IvshmemMessagePort::attach`.
///
/// Shared bytes may be accessed concurrently by the device and peer address
/// spaces. Callers must not create ordinary references or exclusive borrows
/// over the range. Use volatile accesses for testing and the aligned atomic
/// protocol operations owned by the message layer for runtime communication.
/// Raw writes are permitted only when [`Self::is_owned_by_self`] is true and
/// the caller is the section's unique writer. A remote peer's range must be
/// consumed through [`Self::as_const_ptr`] and read as `*const u8`.
pub struct OutputSection<'a> {
    base: NonNull<u8>,
    owner: u32,
    peer: u32,
    size: usize,
    _mapping: PhantomData<&'a Mapping>,
}

impl OutputSection<'_> {
    /// Whether local writes are permitted by the BAR2 ownership policy.
    pub const fn is_owned_by_self(&self) -> bool {
        self.peer == self.owner
    }

    /// Size of this output section in bytes.
    pub const fn len(&self) -> usize {
        self.size
    }

    /// Returns whether the output section has no bytes.
    pub const fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Returns a mutable raw pointer to this section for the owning guest.
    ///
    /// The pointer remains valid for [`Self::len`] bytes while the owning
    /// device and this section borrow remain alive. Writes are valid only when
    /// [`Self::is_owned_by_self`] is true; readers of a remote section must use
    /// [`Self::as_const_ptr`].
    pub fn as_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    /// Returns a read-only raw pointer to this section for any peer.
    pub fn as_const_ptr(&self) -> *const u8 {
        self.base.as_ptr()
    }

    /// Reads one aligned 32-bit word from this section.
    pub fn read_u32(&self, offset: usize) -> Result<u32, IvshmemPciError> {
        self.check_scalar(offset, size_of::<u32>())?;
        // SAFETY: the range and natural alignment were checked, and the
        // section borrow keeps the mapping alive.
        Ok(unsafe { core::ptr::read_volatile(self.base.as_ptr().add(offset).cast::<u32>()) })
    }

    /// Writes one aligned 32-bit word to this guest's own section.
    pub fn write_u32(&self, offset: usize, value: u32) -> Result<(), IvshmemPciError> {
        self.check_write_scalar(offset, size_of::<u32>())?;
        // SAFETY: ownership, range, and natural alignment were checked.
        unsafe {
            core::ptr::write_volatile(self.base.as_ptr().add(offset).cast::<u32>(), value);
        }
        Ok(())
    }

    /// Reads one aligned 64-bit word from this section.
    pub fn read_u64(&self, offset: usize) -> Result<u64, IvshmemPciError> {
        self.check_scalar(offset, size_of::<u64>())?;
        // SAFETY: the range and natural alignment were checked, and the
        // section borrow keeps the mapping alive.
        Ok(unsafe { core::ptr::read_volatile(self.base.as_ptr().add(offset).cast::<u64>()) })
    }

    /// Writes one aligned 64-bit word to this guest's own section.
    pub fn write_u64(&self, offset: usize, value: u64) -> Result<(), IvshmemPciError> {
        self.check_write_scalar(offset, size_of::<u64>())?;
        // SAFETY: ownership, range, and natural alignment were checked.
        unsafe {
            core::ptr::write_volatile(self.base.as_ptr().add(offset).cast::<u64>(), value);
        }
        Ok(())
    }

    /// Copies bytes out of this section.
    pub fn read_bytes(&self, offset: usize, output: &mut [u8]) -> Result<(), IvshmemPciError> {
        self.check_bounds(offset, output.len())?;
        for (index, byte) in output.iter_mut().enumerate() {
            // SAFETY: the complete destination range was checked once.
            *byte = unsafe { core::ptr::read_volatile(self.base.as_ptr().add(offset + index)) };
        }
        Ok(())
    }

    /// Copies bytes into this guest's own section.
    pub fn write_bytes(&self, offset: usize, input: &[u8]) -> Result<(), IvshmemPciError> {
        self.check_write_bounds(offset, input.len())?;
        for (index, byte) in input.iter().copied().enumerate() {
            // SAFETY: ownership and the complete destination range were
            // checked once.
            unsafe {
                core::ptr::write_volatile(self.base.as_ptr().add(offset + index), byte);
            }
        }
        Ok(())
    }

    fn check_write_bounds(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        if !self.is_owned_by_self() {
            return Err(IvshmemPciError::NotOutputOwner { peer: self.peer });
        }
        self.check_bounds(offset, width)
    }

    fn check_write_scalar(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        self.check_write_bounds(offset, width)?;
        self.check_alignment(offset, width)
    }

    fn check_scalar(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        self.check_bounds(offset, width)?;
        self.check_alignment(offset, width)
    }

    fn check_bounds(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        let end = offset
            .checked_add(width)
            .ok_or(IvshmemPciError::AccessOutOfRange {
                offset,
                width,
                region_size: self.size,
            })?;
        if end > self.size {
            return Err(IvshmemPciError::AccessOutOfRange {
                offset,
                width,
                region_size: self.size,
            });
        }
        Ok(())
    }

    fn check_alignment(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        let address = (self.base.as_ptr() as usize)
            .checked_add(offset)
            .ok_or(IvshmemPciError::UnalignedAccess { offset, width })?;
        if width != 0 && !address.is_multiple_of(width) {
            return Err(IvshmemPciError::UnalignedAccess { offset, width });
        }
        Ok(())
    }
}

/// Errors reported while discovering or accessing the ivshmem endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IvshmemPciError {
    /// The boot FDT is unavailable.
    NoBootFdt,
    /// More than one generic ECAM host exists.
    MultiplePciHosts,
    /// The generic ECAM host does not expose the required single window shape.
    InvalidPciHost,
    /// No ivshmem function exists on bus zero.
    EndpointNotFound,
    /// More than one ivshmem function exists on bus zero.
    AmbiguousEndpoint,
    /// The function identity or register revision does not match.
    ProfileMismatch { expected: u32, actual: u32 },
    /// A class/revision and transport protocol pair is not supported.
    TransportMismatch { class_revision: u32, protocol: u16 },
    /// The function lacks a valid AxVisor 0x09 transport capability.
    CapabilityMismatch,
    /// The function lacks a usable MSI-X table or PBA inside BAR1.
    MsixMismatch,
    /// A BAR is not an assigned memory32 BAR.
    InvalidMemoryBar { bar: u8 },
    /// A BAR is not naturally aligned for the requested size.
    MisalignedBar { bar: u8 },
    /// A BAR lies outside the FDT PCI memory window.
    BarOutsideWindow { bar: u8 },
    /// A BAR's advertised aperture differs from the required profile.
    BarSizeMismatch { bar: u8, expected: u64, actual: u64 },
    /// BAR0 advertises a different peer count from the caller's profile.
    PeerCountMismatch { advertised: u32, configured: u32 },
    /// BAR0 geometry is unavailable or incompatible with the explicit layout.
    InvalidGeometry { common_size: u32, output_size: u32 },
    /// The advertised message-lane geometry cannot describe every peer lane.
    InvalidLaneLayout,
    /// A peer slot is outside the configured profile.
    PeerOutOfRange { peer: u32, max_peers: u32 },
    /// Mapping a physical aperture failed.
    MapFailed { region: &'static str },
    /// An access leaves its containing aperture or section.
    AccessOutOfRange {
        offset: usize,
        width: usize,
        region_size: usize,
    },
    /// A typed register or word access is not naturally aligned.
    UnalignedAccess { offset: usize, width: usize },
    /// A write targets another peer's output section.
    NotOutputOwner { peer: u32 },
}

impl fmt::Display for IvshmemPciError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBootFdt => formatter.write_str("boot FDT is unavailable"),
            Self::MultiplePciHosts => formatter.write_str("boot FDT describes multiple PCI hosts"),
            Self::InvalidPciHost => formatter.write_str(
                "PCI host must expose one aligned bus-zero ECAM and one non-prefetchable Memory32 \
                 window",
            ),
            Self::EndpointNotFound => formatter.write_str("ivshmem endpoint not found on bus 0"),
            Self::AmbiguousEndpoint => formatter.write_str("multiple ivshmem endpoints found"),
            Self::ProfileMismatch { expected, actual } => write!(
                formatter,
                "ivshmem class/revision mismatch: expected {expected:#010x}, got {actual:#010x}"
            ),
            Self::TransportMismatch {
                class_revision,
                protocol,
            } => write!(
                formatter,
                "ivshmem class/revision {class_revision:#010x} and transport protocol \
                 {protocol:#06x} do not form the NC (0x4000) or WB (0x4001) profile"
            ),
            Self::CapabilityMismatch => formatter.write_str(
                "ivshmem AxVisor transport capability is missing or invalid; expected class \
                 0xff0000 revision 3 with 0x09 capability version 2, protocol 0x4000/0x4001, \
                 PEER_EPOCH and DOORBELL_BITMAP features, epoch base 0x200 and stride 8",
            ),
            Self::MsixMismatch => formatter.write_str(
                "ivshmem MSI-X table and PBA must both live inside BAR1 and must not overlap",
            ),
            Self::InvalidMemoryBar { bar } => {
                write!(formatter, "PCI BAR{bar} is not an assigned memory32 BAR")
            }
            Self::MisalignedBar { bar } => write!(formatter, "PCI BAR{bar} is not aligned"),
            Self::BarOutsideWindow { bar } => {
                write!(formatter, "PCI BAR{bar} exceeds the PCI memory window")
            }
            Self::BarSizeMismatch {
                bar,
                expected,
                actual,
            } => write!(
                formatter,
                "PCI BAR{bar} size is {actual:#x}, expected {expected:#x}"
            ),
            Self::PeerCountMismatch {
                advertised,
                configured,
            } => write!(
                formatter,
                "ivshmem max_peers={advertised}, configured profile expects {configured}"
            ),
            Self::InvalidGeometry {
                common_size,
                output_size,
            } => write!(
                formatter,
                "ivshmem geometry is unavailable or incompatible: common_size={common_size:#x} \
                 output_size={output_size:#x}"
            ),
            Self::InvalidLaneLayout => {
                formatter.write_str("ivshmem message-lane geometry is invalid")
            }
            Self::PeerOutOfRange { peer, max_peers } => {
                write!(formatter, "ivshmem peer {peer} is outside 0..{max_peers}")
            }
            Self::MapFailed { region } => write!(formatter, "failed to map {region}"),
            Self::AccessOutOfRange {
                offset,
                width,
                region_size,
            } => write!(
                formatter,
                "access {offset:#x}..{:#x} leaves a {region_size:#x}-byte region",
                offset.saturating_add(*width)
            ),
            Self::UnalignedAccess { offset, width } => {
                write!(formatter, "{width}-byte access at {offset:#x} is unaligned")
            }
            Self::NotOutputOwner { peer } => {
                write!(formatter, "peer {peer} output is read-only")
            }
        }
    }
}

impl core::error::Error for IvshmemPciError {}

struct Mapping {
    ptr: NonNull<u8>,
    size: usize,
}

impl Mapping {
    fn device(base: usize, size: usize, region: &'static str) -> Result<Self, IvshmemPciError> {
        Self::from_virt(ax_mm::iomap(PhysAddr::from_usize(base), size), size, region)
    }

    fn uncached(base: usize, size: usize, region: &'static str) -> Result<Self, IvshmemPciError> {
        Self::from_virt(
            ax_mm::iomap_uncached(PhysAddr::from_usize(base), size),
            size,
            region,
        )
    }

    fn cached(base: usize, size: usize, region: &'static str) -> Result<Self, IvshmemPciError> {
        Self::from_virt(
            ax_mm::iomap_cached(PhysAddr::from_usize(base), size),
            size,
            region,
        )
    }

    fn from_virt(
        mapping: Result<ax_plat::mem::VirtAddr, ax_mm::MmError>,
        size: usize,
        region: &'static str,
    ) -> Result<Self, IvshmemPciError> {
        let address = mapping.map_err(|_| IvshmemPciError::MapFailed { region })?;
        let ptr =
            NonNull::new(address.as_mut_ptr()).ok_or(IvshmemPciError::MapFailed { region })?;
        Ok(Self { ptr, size })
    }

    fn subrange(&self, offset: usize, width: usize) -> Result<NonNull<u8>, IvshmemPciError> {
        self.check_bounds(offset, width)?;
        // SAFETY: the checked range is contained in the live mapping.
        Ok(unsafe { NonNull::new_unchecked(self.ptr.as_ptr().add(offset)) })
    }

    fn check_bounds(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        let end = offset
            .checked_add(width)
            .ok_or(IvshmemPciError::AccessOutOfRange {
                offset,
                width,
                region_size: self.size,
            })?;
        if end > self.size {
            return Err(IvshmemPciError::AccessOutOfRange {
                offset,
                width,
                region_size: self.size,
            });
        }
        Ok(())
    }

    fn check_scalar(&self, offset: usize, width: usize) -> Result<(), IvshmemPciError> {
        self.check_bounds(offset, width)?;
        let address = (self.ptr.as_ptr() as usize)
            .checked_add(offset)
            .ok_or(IvshmemPciError::UnalignedAccess { offset, width })?;
        if width != 0 && !address.is_multiple_of(width) {
            return Err(IvshmemPciError::UnalignedAccess { offset, width });
        }
        Ok(())
    }

    fn read_u16(&self, offset: usize) -> Result<u16, IvshmemPciError> {
        self.check_scalar(offset, size_of::<u16>())?;
        // SAFETY: the range check proves natural alignment and mapping bounds.
        Ok(unsafe { core::ptr::read_volatile(self.ptr.as_ptr().add(offset).cast::<u16>()) })
    }

    fn read_u8(&self, offset: usize) -> Result<u8, IvshmemPciError> {
        self.check_bounds(offset, size_of::<u8>())?;
        // SAFETY: the byte access is contained in the live mapping.
        Ok(unsafe { core::ptr::read_volatile(self.ptr.as_ptr().add(offset)) })
    }

    fn write_u16(&self, offset: usize, value: u16) -> Result<(), IvshmemPciError> {
        self.check_scalar(offset, size_of::<u16>())?;
        // SAFETY: the range check proves natural alignment and mapping bounds.
        unsafe { core::ptr::write_volatile(self.ptr.as_ptr().add(offset).cast::<u16>(), value) };
        Ok(())
    }

    fn read_u32(&self, offset: usize) -> Result<u32, IvshmemPciError> {
        self.check_scalar(offset, size_of::<u32>())?;
        // SAFETY: the range check proves natural alignment and mapping bounds.
        Ok(unsafe { core::ptr::read_volatile(self.ptr.as_ptr().add(offset).cast::<u32>()) })
    }

    fn write_u32(&self, offset: usize, value: u32) -> Result<(), IvshmemPciError> {
        self.check_scalar(offset, size_of::<u32>())?;
        // SAFETY: the range check proves natural alignment and mapping bounds.
        unsafe { core::ptr::write_volatile(self.ptr.as_ptr().add(offset).cast::<u32>(), value) };
        Ok(())
    }
}

struct PciHost {
    ecam_base: usize,
    memory_bus: u64,
    memory_cpu: u64,
    memory_size: u64,
}

impl PciHost {
    fn bar_cpu_address(
        &self,
        bus_address: u32,
        size: usize,
        bar: u8,
    ) -> Result<usize, IvshmemPciError> {
        if bus_address == 0 {
            return Err(IvshmemPciError::InvalidMemoryBar { bar });
        }
        let size = u64::try_from(size).map_err(|_| IvshmemPciError::BarOutsideWindow { bar })?;
        if !u64::from(bus_address).is_multiple_of(size) {
            return Err(IvshmemPciError::MisalignedBar { bar });
        }
        let offset = u64::from(bus_address)
            .checked_sub(self.memory_bus)
            .ok_or(IvshmemPciError::BarOutsideWindow { bar })?;
        if offset
            .checked_add(size)
            .is_none_or(|end| end > self.memory_size)
        {
            return Err(IvshmemPciError::BarOutsideWindow { bar });
        }
        let address = self
            .memory_cpu
            .checked_add(offset)
            .ok_or(IvshmemPciError::BarOutsideWindow { bar })?;
        usize::try_from(address).map_err(|_| IvshmemPciError::BarOutsideWindow { bar })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AxvisorTransportCapability {
    protocol: u16,
    max_peers: u32,
    common_size: u32,
    output_size: u32,
    epoch_offset: u32,
    epoch_stride: u32,
    message_lanes: bool,
}

/// Maps the advertised transport protocol to the BAR2 cache policy.
///
/// The PCI revision no longer participates: revision 3 is the only admitted
/// revision, and the capability protocol word alone selects non-cacheable
/// (`0x4000`) or write-back (`0x4001`) shared memory.
fn transport_policy(protocol: u16) -> Result<Bar2Policy, IvshmemPciError> {
    match protocol {
        AXVISOR_TRANSPORT_PROTOCOL_NC => Ok(Bar2Policy::NormalNonCacheable),
        AXVISOR_TRANSPORT_PROTOCOL_WB => Ok(Bar2Policy::NormalWriteBackInnerShareable),
        protocol => Err(IvshmemPciError::TransportMismatch {
            class_revision: IVSHMEM_CLASS_REVISION,
            protocol,
        }),
    }
}

/// Applies the shared admission rule for the two supported link shapes.
fn transport_profile_valid(policy: Bar2Policy, capability: &AxvisorTransportCapability) -> bool {
    if capability.message_lanes {
        return message_lane_geometry_valid(
            capability.max_peers,
            capability.common_size,
            capability.output_size,
        );
    }

    match policy {
        Bar2Policy::NormalNonCacheable => capability.max_peers == BASELINE_MAX_PEERS,
        Bar2Policy::NormalWriteBackInnerShareable => {
            capability.max_peers == BASELINE_MAX_PEERS && capability.common_size == 0
        }
    }
}

/// Returns whether a message-lane capability can describe every peer lane.
///
/// A lane reserves the whole message channel plus its payload window, so the
/// advertised output must hold one full 8 KiB stride for every remote peer.
fn message_lane_geometry_valid(max_peers: u32, common_size: u32, output_size: u32) -> bool {
    let Some(remote_peers) = max_peers
        .checked_sub(1)
        .filter(|_| (MESSAGE_LANE_MIN_PEERS..=MAX_PROFILE_PEERS).contains(&max_peers))
    else {
        return false;
    };
    let Some(required) = usize::try_from(remote_peers)
        .ok()
        .and_then(|remote_peers| remote_peers.checked_mul(MESSAGE_LANE_MIN_STRIDE))
    else {
        return false;
    };

    common_size == 0
        && usize::try_from(output_size).is_ok_and(|output_size| required <= output_size)
}

fn peer_epoch_layout_valid(max_peers: u32, epoch_offset: usize, epoch_stride: usize) -> bool {
    let Some(state_bytes) = usize::try_from(max_peers)
        .ok()
        .and_then(|max_peers| max_peers.checked_mul(size_of::<u32>()))
    else {
        return false;
    };
    let Some(last_peer_offset) = max_peers
        .checked_sub(1)
        .and_then(|last_peer| usize::try_from(last_peer).ok())
        .and_then(|last_peer| last_peer.checked_mul(epoch_stride))
    else {
        return false;
    };
    let Some(epoch_end) = epoch_offset
        .checked_add(last_peer_offset)
        .and_then(|offset| offset.checked_add(size_of::<u64>()))
    else {
        return false;
    };

    epoch_offset == PEER_EPOCH_OFFSET
        && epoch_stride == PEER_EPOCH_STRIDE
        && epoch_offset.is_multiple_of(size_of::<u64>())
        && state_bytes <= epoch_offset
        && epoch_end <= STATE_TABLE_SIZE
}

fn read_axvisor_transport_capability(
    ecam: &Mapping,
    function_offset: usize,
) -> Result<Option<AxvisorTransportCapability>, IvshmemPciError> {
    let status = ecam.read_u16(function_offset + PCI_STATUS_OFFSET)?;
    if status & PCI_STATUS_CAPABILITY_LIST == 0 {
        return Ok(None);
    }
    let mut offset =
        usize::from(ecam.read_u8(function_offset + PCI_CAPABILITY_POINTER_OFFSET)? & !0b11);
    for _ in 0..PCI_CAPABILITY_LIST_LIMIT {
        let header_end = offset
            .checked_add(2)
            .ok_or(IvshmemPciError::CapabilityMismatch)?;
        if offset == 0 || header_end > PCI_CONFIG_SPACE_SIZE {
            return Ok(None);
        }
        let id = ecam.read_u8(function_offset + offset)?;
        let next = usize::from(ecam.read_u8(function_offset + offset + 1)? & !0b11);
        if id == PCI_CAPABILITY_ID_VENDOR {
            let body_end = header_end
                .checked_add(AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE)
                .ok_or(IvshmemPciError::CapabilityMismatch)?;
            if body_end > PCI_CONFIG_SPACE_SIZE {
                return Ok(None);
            }
            let body = function_offset + header_end;
            let length = ecam.read_u8(body)?;
            let version = ecam.read_u8(body + 1)?;
            let magic = ecam.read_u32(body + 2)?;
            let protocol = ecam.read_u16(body + 6)?;
            let protocol_padding = ecam.read_u16(body + 8)?;
            let features = ecam.read_u32(body + 10)?;
            let epoch_offset = ecam.read_u32(body + 14)?;
            let epoch_stride = ecam.read_u32(body + 18)?;
            let common_size = ecam.read_u32(body + 22)?;
            let output_size = ecam.read_u32(body + 26)?;
            let max_peers = ecam.read_u32(body + 30)?;
            let message_lanes = features & AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES != 0;
            let valid = length == AXVISOR_CAPABILITY_LENGTH
                && version == AXVISOR_CAPABILITY_VERSION
                && magic == AXVISOR_CAPABILITY_MAGIC
                && protocol_padding == 0
                && features & AXVISOR_TRANSPORT_REQUIRED_FEATURES
                    == AXVISOR_TRANSPORT_REQUIRED_FEATURES
                && common_size.is_multiple_of(STATE_TABLE_SIZE as u32)
                && output_size != 0
                && output_size.is_multiple_of(STATE_TABLE_SIZE as u32)
                && (1..=MAX_PROFILE_PEERS).contains(&max_peers)
                && usize::try_from(epoch_offset)
                    .ok()
                    .zip(usize::try_from(epoch_stride).ok())
                    .is_some_and(|(epoch_offset, epoch_stride)| {
                        peer_epoch_layout_valid(max_peers, epoch_offset, epoch_stride)
                    })
                && (!message_lanes
                    || message_lane_geometry_valid(max_peers, common_size, output_size));
            return Ok(valid.then_some(AxvisorTransportCapability {
                protocol,
                max_peers,
                common_size,
                output_size,
                epoch_offset,
                epoch_stride,
                message_lanes,
            }));
        }
        if next == offset || (next != 0 && next < offset + 2) {
            return Ok(None);
        }
        offset = next;
    }
    Ok(None)
}

/// MSI-X capability fields this adapter validates before enabling decode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MsixCapability {
    entries: u16,
    table: u32,
    pba: u32,
}

/// Walks the capability list for the MSI-X capability (`0x11`).
///
/// A device without an MSI-X capability is reported as absent. A capability
/// whose fields do not fit config space is rejected instead of being silently
/// ignored, because an accepted capability is what authorizes vector setup.
fn read_msix_capability(
    ecam: &Mapping,
    function_offset: usize,
) -> Result<Option<MsixCapability>, IvshmemPciError> {
    let status = ecam.read_u16(function_offset + PCI_STATUS_OFFSET)?;
    if status & PCI_STATUS_CAPABILITY_LIST == 0 {
        return Ok(None);
    }
    let mut offset =
        usize::from(ecam.read_u8(function_offset + PCI_CAPABILITY_POINTER_OFFSET)? & !0b11);
    for _ in 0..PCI_CAPABILITY_LIST_LIMIT {
        let header_end = offset.checked_add(2).ok_or(IvshmemPciError::MsixMismatch)?;
        if offset == 0 || header_end > PCI_CONFIG_SPACE_SIZE {
            return Ok(None);
        }
        let id = ecam.read_u8(function_offset + offset)?;
        let next = usize::from(ecam.read_u8(function_offset + offset + 1)? & !0b11);
        if id == PCI_CAPABILITY_ID_MSIX {
            // Message control (u16), table offset/BIR, then PBA offset/BIR.
            let body_end = header_end
                .checked_add(MSIX_CAPABILITY_BODY_SIZE)
                .ok_or(IvshmemPciError::MsixMismatch)?;
            if body_end > PCI_CONFIG_SPACE_SIZE {
                return Ok(None);
            }
            let control = ecam.read_u16(function_offset + header_end)?;
            let table = ecam.read_u32(function_offset + header_end + 2)?;
            let pba = ecam.read_u32(function_offset + header_end + 6)?;
            return Ok(Some(MsixCapability {
                entries: (control & MSIX_TABLE_SIZE_MASK).wrapping_add(1),
                table,
                pba,
            }));
        }
        if next == offset || (next != 0 && next < offset + 2) {
            return Ok(None);
        }
        offset = next;
    }
    Ok(None)
}

/// Verifies the MSI-X table and PBA lie in BAR1 and do not overlap.
///
/// This mirrors the machine-level driver rule: the table and its pending-bit
/// array are the same function's BAR1 subranges, so a capability that points
/// them at another BAR, past the end of the aperture, or at each other is
/// rejected before the guest configures a vector.
fn validate_msix_extents(msix: MsixCapability, bar1_size: u64) -> Result<(), IvshmemPciError> {
    if msix.entries == 0 {
        return Err(IvshmemPciError::MsixMismatch);
    }
    let entries = u64::from(msix.entries);
    let table_len = entries
        .checked_mul(MSIX_TABLE_ENTRY_SIZE)
        .ok_or(IvshmemPciError::MsixMismatch)?;
    let pba_len = entries.div_ceil(u64::from(u8::BITS)).max(1);
    let table = msix_field_range(msix.table, table_len, bar1_size)?;
    let pba = msix_field_range(msix.pba, pba_len, bar1_size)?;
    if table.start < pba.end && pba.start < table.end {
        return Err(IvshmemPciError::MsixMismatch);
    }
    Ok(())
}

/// Resolves one MSI-X offset/BIR field into a BAR1-relative range.
fn msix_field_range(field: u32, len: u64, bar1_size: u64) -> Result<Range<u64>, IvshmemPciError> {
    if field & MSIX_BIR_MASK != u32::from(MSIX_BAR) {
        return Err(IvshmemPciError::MsixMismatch);
    }
    let start = u64::from(field & !MSIX_BIR_MASK);
    let end = start
        .checked_add(len)
        .ok_or(IvshmemPciError::MsixMismatch)?;
    if end > bar1_size {
        return Err(IvshmemPciError::MsixMismatch);
    }
    Ok(start..end)
}

fn configured_pci_host() -> Result<PciHost, IvshmemPciError> {
    let fdt = ax_plat::boot::get_fdt().ok_or(IvshmemPciError::NoBootFdt)?;
    let fdt = fdt_parser::cache::Fdt::from_bytes(fdt.as_slice())
        .map_err(|_| IvshmemPciError::InvalidPciHost)?;
    let mut hosts = fdt.find_compatible(&["pci-host-ecam-generic"]).into_iter();
    let node = hosts.next().ok_or(IvshmemPciError::InvalidPciHost)?;
    if hosts.next().is_some() {
        return Err(IvshmemPciError::MultiplePciHosts);
    }
    let mut registers = node
        .reg()
        .map_err(|_| IvshmemPciError::InvalidPciHost)?
        .into_iter();
    let ecam = registers.next().ok_or(IvshmemPciError::InvalidPciHost)?;
    if registers.next().is_some()
        || ecam.size != Some(ECAM_SIZE)
        || !ecam.address.is_multiple_of(ECAM_SIZE as u64)
    {
        return Err(IvshmemPciError::InvalidPciHost);
    }
    let fdt_parser::cache::Node::Pci(pci) = node else {
        return Err(IvshmemPciError::InvalidPciHost);
    };
    if pci.bus_range() != Some(0..0)
        || pci
            .find_property("bus-range")
            .is_none_or(|property| property.raw_value().len() < 8)
    {
        return Err(IvshmemPciError::InvalidPciHost);
    }
    // The typed PCI parser assumes two parent address cells and treats
    // configuration space as memory32. Keep the generic cell-aware decoder.
    let ranges =
        fdt_parser::cache::NodeBase::ranges(&pci).ok_or(IvshmemPciError::InvalidPciHost)?;
    let mut ranges = ranges.iter();
    let memory = ranges.next().ok_or(IvshmemPciError::InvalidPciHost)?;
    let mut child = memory.child_bus_address();
    let flags = child.next().ok_or(IvshmemPciError::InvalidPciHost)?;
    let high = child.next().ok_or(IvshmemPciError::InvalidPciHost)?;
    let low = child.next().ok_or(IvshmemPciError::InvalidPciHost)?;
    if ranges.next().is_some()
        || child.next().is_some()
        || (flags >> 24) & 3 != 2
        || flags & (1 << 30) != 0
        || memory.size == 0
    {
        return Err(IvshmemPciError::InvalidPciHost);
    }
    let memory_bus = (u64::from(high) << 32) | u64::from(low);
    let memory_cpu = memory.parent_bus_address().as_u64();
    memory_bus
        .checked_add(memory.size)
        .filter(|end| *end <= 1 << 32)
        .ok_or(IvshmemPciError::InvalidPciHost)?;
    memory_cpu
        .checked_add(memory.size)
        .ok_or(IvshmemPciError::InvalidPciHost)?;
    Ok(PciHost {
        ecam_base: usize::try_from(ecam.address).map_err(|_| IvshmemPciError::InvalidPciHost)?,
        memory_bus,
        memory_cpu,
        memory_size: memory.size,
    })
}

fn checked_memory_bar(value: u32, bar: u8) -> Result<u32, IvshmemPciError> {
    if value & PCI_BAR_IO_SPACE != 0 || value & PCI_BAR_TYPE_MASK != 0 {
        return Err(IvshmemPciError::InvalidMemoryBar { bar });
    }
    let address = value & PCI_BAR_ADDRESS_MASK;
    if address == 0 {
        return Err(IvshmemPciError::InvalidMemoryBar { bar });
    }
    Ok(address)
}

fn probe_memory_bar_size(
    ecam: &Mapping,
    function_offset: usize,
    bar_offset: usize,
    bar: u8,
) -> Result<(u32, u64), IvshmemPciError> {
    let command_offset = function_offset + PCI_COMMAND_OFFSET;
    let register_offset = function_offset + bar_offset;
    let original_command = ecam.read_u16(command_offset)?;
    let original_value = ecam.read_u32(register_offset)?;
    let original_address = checked_memory_bar(original_value, bar)?;

    ecam.write_u16(
        command_offset,
        original_command & !PCI_COMMAND_MEMORY_ENABLE,
    )?;
    let probe = ecam
        .write_u32(register_offset, u32::MAX)
        .and_then(|()| ecam.read_u32(register_offset));
    // Restore the complete BAR dword so probing does not clear attributes
    // such as the prefetchable bit advertised by BAR2.
    let restore_bar = ecam.write_u32(register_offset, original_value);
    let restore_command = ecam.write_u16(command_offset, original_command);
    restore_bar?;
    restore_command?;

    let size_mask = probe?;
    let address_mask = size_mask & PCI_BAR_ADDRESS_MASK;
    let size = u64::from((!address_mask).wrapping_add(1));
    Ok((original_address, size))
}

fn expect_bar_size(bar: u8, expected: u64, actual: u64) -> Result<(), IvshmemPciError> {
    if expected != actual {
        return Err(IvshmemPciError::BarSizeMismatch {
            bar,
            expected,
            actual,
        });
    }
    Ok(())
}
