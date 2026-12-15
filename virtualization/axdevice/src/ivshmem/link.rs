//! Link identity, peer lifecycle, and the process-level registry.
//!
//! The registry is the only cross-VM entry point. It is created once by the
//! AxVisor assembly and injected explicitly into every VM configuration
//! build; links are shared by `Arc` and disappear when the last reservation
//! or attachment drops. A reservation and every attachment derived from it
//! share one ownership value, so the slot stays reserved while any of them
//! lives: dropping the configuration identity before the endpoint detaches
//! never frees the peer id for reuse. Releasing the last owner returns the slot
//! to vacant in the same lifecycle: the slot's state entry and its private
//! output payload are cleared, its host-owned epoch advances, and a later
//! reservation may take the slot again without recreating the link. The
//! registry prunes a link whose last peer left, so a long-lived process cannot
//! accumulate idle skeletons.
//!
//! Lock order is registry -> link state -> peer epochs -> backing. Shared
//! backing allocation and retirement scrubbing happen outside the registry
//! and link state locks; sink callbacks run after every lock is released.
//!
//! Clearing one released slot's output payload can span a whole output
//! section, so it runs with the lifecycle lock released. The slot is parked in
//! an intermediate state that no reservation, attachment or doorbell may take
//! while it is being scrubbed, and it becomes vacant again only after the
//! payload was cleared and its host-owned epoch was published.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt,
    sync::atomic::{AtomicU32, Ordering},
};

use ax_sync::RawSpinLock;

use super::{
    SharedBarBacking,
    doorbell::{Doorbell, DoorbellEvent, IvshmemEventSink},
    error::IvshmemError,
    layout::{IvshmemMemoryLayout, SectionDesc},
    shared_memory::{SharedMemoryProvider, SharedMemoryRequest, SharedMemoryType},
};

/// The only doorbell vector supported by the current link profile.
const SUPPORTED_DOORBELL_VECTOR: u16 = 0;

/// Interval between repeated doorbell diagnostics: the first ignored write
/// logs immediately and every 1024th repetition of the same reason logs
/// again.
const DOORBELL_DIAGNOSTIC_INTERVAL: u32 = 1024;

/// Per-reason counters for ignored doorbell writes.
///
/// Diagnostics never change guest-visible behaviour, so the counters carry no
/// synchronisation role and use `Relaxed` ordering; they only drive the
/// rate-limited logging decision.
#[derive(Default)]
struct IgnoredDoorbellCounters {
    unsupported_vector: AtomicU32,
    out_of_profile: AtomicU32,
    not_attached: AtomicU32,
    delivery_failed: AtomicU32,
}

impl IgnoredDoorbellCounters {
    /// Increments `counter` and returns whether this occurrence should log.
    fn should_log(counter: &AtomicU32) -> bool {
        let occurrence = counter.fetch_add(1, Ordering::Relaxed) + 1;
        occurrence == 1 || occurrence.is_multiple_of(DOORBELL_DIAGNOSTIC_INTERVAL)
    }
}

/// Stable identity of one shared-memory link inside the AxVisor process.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LinkId(u32);

impl LinkId {
    /// Creates a link identity from its raw configuration value.
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    /// Returns the raw configuration value.
    pub const fn value(self) -> u32 {
        self.0
    }
}

impl fmt::Display for LinkId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Existing raw-profile ceiling: 15 state entries fit in one state-table page
/// and fifteen 4 KiB outputs still fit the legacy 64 KiB BAR2 shape.
pub const MAX_PEERS_LIMIT: u16 = 15;

/// Maximum slot count of one configured message-lane link.
///
/// One slot belongs to the local owner, leaving at most 99 remote peers.
pub const MESSAGE_LANES_MAX_PEERS: u16 = 100;

/// Largest BAR2 of a message-lane profile, including a full 4 KiB payload in
/// every one of the 9,900 directed lanes.
pub const MESSAGE_LANES_MAX_BAR2_SIZE: u64 = 0x1000_0000;

/// Fixed host-side storage for every peer slot of the largest supported
/// message-lane profile.
const PEER_SLOT_CAPACITY: usize = MESSAGE_LANES_MAX_PEERS as usize;

/// Largest BAR2 retained by the legacy raw-profile contract.
const MAX_RAW_BAR2_SIZE: u64 = 0x0200_0000;

/// Minimum owner-output stride that can hold one version-2 message lane and
/// the shared payload window. The channel control area is exactly 8 KiB with
/// no hole, so a lane needs one aligned 8 KiB stride.
const MESSAGE_LANE_MIN_STRIDE: u64 = 8 * 1024;

/// Guest cache policy of the BAR2 shared-memory transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bar2CachePolicy {
    /// Legacy Normal Non-cacheable guest mappings over the shared backing.
    NonCacheable,
    /// Normal Inner Shareable Write-Back guest mappings.
    ///
    /// This is the default for message-lane profiles and can be explicitly
    /// enabled for the legacy double-peer profile. The host administrator
    /// must provision a cache-coherent host and only attach managed guests
    /// that use compatible Normal Write-Back mappings.
    WriteBack,
}

impl Bar2CachePolicy {
    /// Returns the shared-memory type this policy asks the provider for.
    ///
    /// The value is a request, not a fact: the grant derived from the storage a
    /// provider hands over confirms what every alias really carries.
    pub const fn memory_type(self) -> SharedMemoryType {
        match self {
            Self::NonCacheable => SharedMemoryType::NonCacheable,
            Self::WriteBack => SharedMemoryType::WriteBack,
        }
    }
}

/// Layout parameters of one link, identical across all its reservations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkProfile {
    max_peers: u16,
    common_size: u64,
    output_size: u64,
    sections_size: u64,
    bar2_size: u64,
    bar2_cache_policy: Bar2CachePolicy,
    message_lanes: bool,
}

impl LinkProfile {
    /// The frozen double-peer baseline of F2–F7: two peers, no common
    /// section, one 28 KiB output page-range per peer, and the legacy
    /// non-cacheable BAR2 policy.
    pub const fn baseline() -> Self {
        Self {
            max_peers: 2,
            common_size: 0,
            output_size: 0x7000,
            sections_size: 0x1000 + 2 * 0x7000,
            bar2_size: 0x1_0000,
            bar2_cache_policy: Bar2CachePolicy::NonCacheable,
            message_lanes: false,
        }
    }

    /// Creates one validated raw profile.
    ///
    /// Rules: `1 <= max_peers <= MAX_PEERS_LIMIT`; `common_size` is zero or
    /// a 4 KiB multiple; `output_size` is a positive 4 KiB multiple. The
    /// power-of-two BAR2 size is derived here so all link lifecycles use one
    /// checked result, with the historical 64 KiB size as its floor. Raw
    /// profiles retain the historical 15-peer and 32 MiB limits. New profiles
    /// use the legacy non-cacheable BAR2 policy until
    /// [`Self::with_bar2_cache_policy`] explicitly selects another policy.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::InvalidProfile`] when any rule is violated.
    pub fn new(max_peers: u16, common_size: u64, output_size: u64) -> Result<Self, IvshmemError> {
        Self::derive(
            max_peers,
            common_size,
            output_size,
            false,
            Bar2CachePolicy::NonCacheable,
        )
    }

    /// Creates one validated Message V1 lane profile.
    ///
    /// This constructor admits up to [`MESSAGE_LANES_MAX_PEERS`] slots and a
    /// BAR2 ceiling of [`MESSAGE_LANES_MAX_BAR2_SIZE`]. Raw profiles continue
    /// to use [`Self::new`] and its historical capacity. Message-lane profiles
    /// default to [`Bar2CachePolicy::WriteBack`]; callers can explicitly select
    /// [`Bar2CachePolicy::NonCacheable`] with
    /// [`Self::with_bar2_cache_policy`].
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::InvalidProfile`] when any raw geometry or
    /// message-lane rule is violated.
    pub fn new_message_lanes(
        max_peers: u16,
        common_size: u64,
        output_size: u64,
    ) -> Result<Self, IvshmemError> {
        Self::derive(
            max_peers,
            common_size,
            output_size,
            true,
            Bar2CachePolicy::WriteBack,
        )
    }

    fn derive(
        max_peers: u16,
        common_size: u64,
        output_size: u64,
        message_lanes: bool,
        bar2_cache_policy: Bar2CachePolicy,
    ) -> Result<Self, IvshmemError> {
        const PAGE: u64 = 0x1000;
        let reject = |detail: String| IvshmemError::InvalidProfile { detail };
        let peer_limit = if message_lanes {
            MESSAGE_LANES_MAX_PEERS
        } else {
            MAX_PEERS_LIMIT
        };
        if max_peers == 0 || max_peers > peer_limit {
            return Err(reject(alloc::format!(
                "max peers {max_peers} must be within 1..={peer_limit}"
            )));
        }
        if !common_size.is_multiple_of(PAGE) {
            return Err(reject(alloc::format!(
                "common size {common_size:#x} is not {PAGE:#x}-aligned"
            )));
        }
        if output_size == 0 || !output_size.is_multiple_of(PAGE) {
            return Err(reject(alloc::format!(
                "output size {output_size:#x} must be a positive {PAGE:#x} multiple"
            )));
        }
        let sections_size = u64::from(max_peers)
            .checked_mul(output_size)
            .and_then(|outputs| PAGE.checked_add(common_size)?.checked_add(outputs))
            .ok_or_else(|| reject("BAR2 section sizes overflow u64".into()))?;
        let bar2_size = sections_size
            .checked_next_power_of_two()
            .ok_or_else(|| reject("BAR2 size overflows u64".into()))?
            .max(super::SHARED_MEMORY_SIZE);
        let bar2_limit = if message_lanes {
            MESSAGE_LANES_MAX_BAR2_SIZE
        } else {
            MAX_RAW_BAR2_SIZE
        };
        if bar2_size > bar2_limit {
            return Err(reject(alloc::format!(
                "BAR2 size {bar2_size:#x} for {max_peers} peers exceeds the {bar2_limit:#x} \
                 profile limit"
            )));
        }
        if message_lanes {
            Self::validate_message_lane_geometry(max_peers, common_size, output_size)?;
        }
        Self::validate_bar2_cache_policy(common_size, bar2_cache_policy)?;
        Ok(Self {
            max_peers,
            common_size,
            output_size,
            sections_size,
            bar2_size,
            bar2_cache_policy,
            message_lanes,
        })
    }

    /// Selects the BAR2 guest cache policy for this profile.
    ///
    /// Write-back requires no common section: a shared read/write region would
    /// let several writers alias the same cache lines. Every other geometry is
    /// admissible. The host administrator is responsible for provisioning a
    /// coherent host and managed guests with compatible Normal Inner Shareable
    /// Write-Back mappings; this device boundary has no reliable host-coherence
    /// query.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::InvalidProfile`] when the requested policy
    /// violates those write-back constraints.
    pub fn with_bar2_cache_policy(
        mut self,
        bar2_cache_policy: Bar2CachePolicy,
    ) -> Result<Self, IvshmemError> {
        Self::validate_bar2_cache_policy(self.common_size, bar2_cache_policy)?;
        self.bar2_cache_policy = bar2_cache_policy;
        Ok(self)
    }

    /// Enables per-peer Message V1 lanes in every owner output section.
    ///
    /// This opt-in profile requires 3 to [`MESSAGE_LANES_MAX_PEERS`] peers,
    /// no common section, and at least one 4 KiB-aligned 12 KiB stride for
    /// every non-owner peer. The existing cache policy is preserved; profiles
    /// created by [`Self::new`] retain their legacy non-cacheable policy,
    /// while [`Self::new_message_lanes`] defaults new lane profiles to
    /// write-back.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::InvalidProfile`] when the peer count, common
    /// section, cache policy, or owner-output geometry cannot carry the
    /// complete message-lane profile.
    pub fn with_message_lanes(self) -> Result<Self, IvshmemError> {
        Self::derive(
            self.max_peers,
            self.common_size,
            self.output_size,
            true,
            self.bar2_cache_policy,
        )
    }

    fn validate_bar2_cache_policy(
        common_size: u64,
        bar2_cache_policy: Bar2CachePolicy,
    ) -> Result<(), IvshmemError> {
        if bar2_cache_policy != Bar2CachePolicy::WriteBack {
            return Ok(());
        }
        if common_size != 0 {
            return Err(IvshmemError::InvalidProfile {
                detail: alloc::format!(
                    "write-back BAR2 requires no common section, but the profile has \
                     {common_size:#x} bytes"
                ),
            });
        }
        Ok(())
    }

    fn validate_message_lane_geometry(
        max_peers: u16,
        common_size: u64,
        output_size: u64,
    ) -> Result<(), IvshmemError> {
        const PAGE: u64 = 0x1000;
        let reject = |detail: String| IvshmemError::InvalidProfile { detail };
        if !(3..=MESSAGE_LANES_MAX_PEERS).contains(&max_peers) {
            return Err(reject(alloc::format!(
                "message-lane profile requires 3..={MESSAGE_LANES_MAX_PEERS} peers, but max peers \
                 is {max_peers}"
            )));
        }
        if common_size != 0 {
            return Err(reject(alloc::format!(
                "message-lane profile requires no common section, but common size is {:#x}",
                common_size
            )));
        }
        let peer_lanes = u64::from(max_peers)
            .checked_sub(1)
            .ok_or_else(|| reject("message-lane peer count underflows".into()))?;
        let lane_stride = output_size
            .checked_div(peer_lanes)
            .and_then(|share| share.checked_div(PAGE))
            .and_then(|pages| pages.checked_mul(PAGE))
            .ok_or_else(|| reject("message-lane geometry overflows u64".into()))?;
        if lane_stride < MESSAGE_LANE_MIN_STRIDE {
            return Err(reject(alloc::format!(
                "message-lane stride {lane_stride:#x} for {} peers is below the {:#x}-byte \
                 minimum derived from output size {:#x}",
                max_peers,
                MESSAGE_LANE_MIN_STRIDE,
                output_size
            )));
        }
        let lane_bytes = lane_stride
            .checked_mul(peer_lanes)
            .ok_or_else(|| reject("message-lane geometry overflows u64".into()))?;
        if lane_bytes > output_size {
            return Err(reject(alloc::format!(
                "message-lane geometry {lane_bytes:#x} exceeds output size {:#x}",
                output_size
            )));
        }
        Ok(())
    }

    /// Returns the configured peer count.
    pub const fn max_peers(self) -> u16 {
        self.max_peers
    }

    /// Returns the configured common-section size in bytes.
    pub const fn common_size(self) -> u64 {
        self.common_size
    }

    /// Returns the configured per-peer output-section size in bytes.
    pub const fn output_size(self) -> u64 {
        self.output_size
    }

    /// Returns the power-of-two BAR2 size derived from this profile.
    ///
    /// This is the guest-visible address capacity: a BAR needs a power-of-two
    /// size for address decoding. The host allocation uses
    /// [`Self::sections_size`] instead, which is the exact extent of the state
    /// page, the optional common section and every output section.
    pub const fn bar2_size(self) -> u64 {
        self.bar2_size
    }

    /// Returns the exact byte extent of the derived BAR2 sections.
    ///
    /// `0x1000 + common_size + max_peers * output_size`: everything the layout
    /// can hand to a guest, without the power-of-two padding that only the
    /// address decoder needs. The shared backing is allocated with this size so
    /// a 100-peer profile reserves about 154 MiB instead of 256 MiB.
    pub const fn sections_size(self) -> u64 {
        self.sections_size
    }

    /// Returns the BAR2 guest cache policy.
    pub const fn bar2_cache_policy(self) -> Bar2CachePolicy {
        self.bar2_cache_policy
    }

    /// Returns whether owner output sections carry per-peer Message V1 lanes.
    pub const fn message_lanes(self) -> bool {
        self.message_lanes
    }

    /// Returns the shared-memory request this profile submits to its provider.
    ///
    /// Only the derived sections are requested: the power-of-two BAR2 size
    /// exists for address decoding, not for storage, so the reserved tail beyond
    /// the sections is never allocated and never mapped.
    pub const fn shared_memory_request(self) -> SharedMemoryRequest {
        SharedMemoryRequest::new(
            self.sections_size,
            0x1000,
            self.bar2_cache_policy.memory_type(),
        )
    }
}

/// Monotonic lifetime counter of one link object.
///
/// The value increments every time the link transitions from "no
/// reservations and no attachments" back to an active reservation. Any
/// reference captured before the transition is stale.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct LinkGeneration(u64);

impl LinkGeneration {
    /// Creates the initial generation of a fresh link.
    pub const fn initial() -> Self {
        Self(0)
    }

    /// Returns the raw generation value.
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Returns the next generation.
    const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl core::fmt::Display for LinkGeneration {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Identity of one peer slot inside a link.
///
/// The range is checked against the link profile when a reservation is
/// created, not by this newtype.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PeerId(u16);

impl PeerId {
    /// Creates a peer identity from its raw configuration value.
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    /// Returns the raw configuration value.
    pub const fn value(self) -> u16 {
        self.0
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Lifecycle state of one peer slot.
#[derive(Clone, Copy, Debug)]
enum PeerSlot {
    /// Free for a new reservation.
    ///
    /// A released reservation also lands here after its state entry, output
    /// payload and host-owned epoch have been reconciled, so the slot is
    /// immediately reusable.
    Vacant,
    /// Held by one configuration identity; no runtime attached yet.
    Reserved,
    /// Bound to one runtime endpoint build.
    Attached { generation: u64 },
    /// Detached from its last owner and parked while its payload is cleared
    /// outside the lifecycle lock.
    ///
    /// No reservation, attachment or doorbell may take a parked slot. It
    /// becomes vacant only after the scrub and the epoch publish both
    /// succeeded, so the one release that parked it stays the only owner of
    /// its cleanup. A parked slot also keeps the lifecycle from retiring.
    Releasing,
}

/// Peer-slot table protected by one link-local lock.
struct LinkPeers {
    next_attachment_generation: u64,
    slots: Box<[PeerSlot]>,
    /// Live attachment count; a link with attachments never goes inactive.
    attached: usize,
    /// Per-attachment event sinks; entries follow the slot lifecycle:
    /// attach clears any stale entry, `set_event_sink` fills it, detach
    /// removes it.
    sinks: BTreeMap<PeerId, Arc<dyn IvshmemEventSink>>,
}

/// Fixed-size survivor snapshot built while the link lock is held.
struct SinkBatch {
    slots: [Option<Arc<dyn IvshmemEventSink>>; PEER_SLOT_CAPACITY],
    len: usize,
}

impl SinkBatch {
    fn new() -> Self {
        Self {
            slots: core::array::from_fn(|_| None),
            len: 0,
        }
    }

    fn push(&mut self, sink: Arc<dyn IvshmemEventSink>) {
        if let Some(slot) = self.slots.get_mut(self.len) {
            *slot = Some(sink);
            self.len += 1;
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Arc<dyn IvshmemEventSink>> {
        self.slots[..self.len].iter().filter_map(Option::as_ref)
    }
}

/// Lifecycle state of one link object.
enum LinkState {
    /// No reservations and no attachments. The detached backing is zeroed
    /// outside this lock; the registry drops an idle skeleton so a long-lived
    /// process does not accumulate them.
    Inactive { generation: LinkGeneration },
    /// At least one reservation or attachment; backing allocated.
    Active {
        generation: LinkGeneration,
        backing: Arc<SharedBarBacking>,
        peers: LinkPeers,
    },
}

/// Shared state of one ivshmem link: profile, backing, and peer slots.
pub struct IvshmemLink {
    id: LinkId,
    profile: LinkProfile,
    layout: IvshmemMemoryLayout,
    state: RawSpinLock<LinkState>,
    /// Host-owned lifecycle epochs survive inactive periods and backing
    /// replacement. The initial nonzero value distinguishes a live observed
    /// generation from never-initialized guest state.
    peer_epochs: RawSpinLock<[u64; PEER_SLOT_CAPACITY]>,
    /// Host memory provider every lifecycle of this link asks for its backing.
    provider: Arc<dyn SharedMemoryProvider>,
    ignored_doorbell: IgnoredDoorbellCounters,
    /// Registry entry that owns this link; pruning an idle link needs it.
    table: Weak<LinkTable>,
}

impl IvshmemLink {
    fn new(
        id: LinkId,
        profile: LinkProfile,
        provider: Arc<dyn SharedMemoryProvider>,
        table: &Arc<LinkTable>,
    ) -> Result<Self, IvshmemError> {
        let layout = IvshmemMemoryLayout::derive(profile.bar2_size(), profile)?;
        Ok(Self {
            id,
            profile,
            layout,
            state: RawSpinLock::new(LinkState::Inactive {
                generation: LinkGeneration::initial(),
            }),
            peer_epochs: RawSpinLock::new([1; PEER_SLOT_CAPACITY]),
            provider,
            ignored_doorbell: IgnoredDoorbellCounters::default(),
            table: Arc::downgrade(table),
        })
    }

    /// Returns the link identity.
    pub const fn id(&self) -> LinkId {
        self.id
    }

    /// Returns the peer count of the frozen link profile.
    pub const fn max_peers(&self) -> u16 {
        self.profile.max_peers()
    }

    /// Returns the frozen link profile.
    pub const fn profile(&self) -> LinkProfile {
        self.profile
    }

    /// Returns the generation of the current (or most recently completed)
    /// lifecycle.
    pub fn generation(&self) -> LinkGeneration {
        match &*self.state.lock_irqsave() {
            LinkState::Inactive { generation } => *generation,
            LinkState::Active { generation, .. } => *generation,
        }
    }

    /// Returns the shared BAR2 backing of the active lifecycle.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::PeerNotReserved`] while the link is inactive
    /// (backing released, guest endpoints impossible).
    pub fn backing(&self) -> Result<Arc<SharedBarBacking>, IvshmemError> {
        let state = self.state.lock_irqsave();
        match &*state {
            LinkState::Active { backing, .. } => Ok(Arc::clone(backing)),
            LinkState::Inactive { .. } => Err(IvshmemError::PeerNotReserved {
                link: self.id.value(),
                peer: 0,
            }),
        }
    }

    /// Returns the BAR2 size of the link profile.
    pub const fn bar2_size(&self) -> u64 {
        self.profile.bar2_size()
    }

    /// Returns the frozen BAR2 layout of this link.
    pub const fn layout(&self) -> &IvshmemMemoryLayout {
        &self.layout
    }

    /// Returns whether this link holds neither a reservation nor an
    /// attachment.
    fn is_idle(&self) -> bool {
        matches!(&*self.state.lock_irqsave(), LinkState::Inactive { .. })
    }

    /// Publishes the peer's BAR0 State value into its state-table entry.
    ///
    /// Called by the owning endpoint's BAR0 State write path, outside the
    /// endpoint register lock.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::PeerOutOfProfile`] for an unknown peer and
    /// [`IvshmemError::SharedMemoryOutOfRange`] if the entry write would
    /// leave the backing (a layout bug, not a guest condition).
    pub fn publish_state(&self, peer: PeerId, value: u32) -> Result<(), IvshmemError> {
        let offset = self
            .layout
            .state_entry_offset(peer, self.profile.max_peers())?;
        let backing = self.backing()?;
        backing.write_u32_release(offset, value)
    }

    /// Clears the peer's state-table entry; called from endpoint reset.
    /// The same errors as `publish_state()` apply.
    pub fn clear_state(&self, peer: PeerId) -> Result<(), IvshmemError> {
        self.publish_state(peer, 0)
    }

    /// Clears one attached peer's STATE entry, advances its host-owned
    /// lifecycle epoch, and notifies every other attached peer.
    ///
    /// The backing remains the same lifecycle allocation, so payload and
    /// protocol bytes not owned by guest STATE stay available for recovery.
    /// The epoch is written before any sink runs. Sinks are invoked after the
    /// link state and backing locks have been released.
    fn reset_peer(&self, peer: PeerId, attachment_generation: u64) -> Result<(), IvshmemError> {
        let (sinks, epoch) = {
            let state = self.state.lock_irqsave();
            let LinkState::Active { backing, peers, .. } = &*state else {
                return Err(IvshmemError::PeerNotReserved {
                    link: self.id.value(),
                    peer: peer.value(),
                });
            };
            let attached = matches!(
                peers.slots.get(usize::from(peer.value())),
                Some(PeerSlot::Attached { generation })
                    if *generation == attachment_generation
            );
            if !attached {
                return Err(IvshmemError::PeerNotReserved {
                    link: self.id.value(),
                    peer: peer.value(),
                });
            }
            let state_offset = self
                .layout
                .state_entry_offset(peer, self.profile.max_peers())?;
            backing.write_u32_release(state_offset, 0)?;
            let epoch = self.advance_epoch(peer)?;
            let epoch_offset = self
                .layout
                .peer_epoch_offset(peer, self.profile.max_peers())?;
            backing.write_u64_release(epoch_offset, epoch)?;
            (Self::surviving_sinks(peers, peer), epoch)
        };
        self.notify_epoch_change(sinks, peer, epoch);
        Ok(())
    }

    /// Routes one doorbell from the writing endpoint to the target peer.
    ///
    /// Out-of-profile targets, inactive targets, and unsupported vectors are
    /// specification-defined no-ops with rate-limited diagnostics; a guest
    /// doorbell never becomes a device access error or a VM abort. The
    /// target sink is cloned out of the peer table and invoked after the
    /// lock is released, so sink implementations never run under the
    /// peer-table lock.
    pub fn deliver_doorbell(&self, source: PeerId, doorbell: Doorbell) {
        let target = doorbell.target();
        if !matches!(&*self.state.lock_irqsave(), LinkState::Active { .. }) {
            // The only guest-triggered path stays a specification no-op
            // while the link is inactive; sinks cannot exist anyway.
            return;
        }
        if doorbell.vector() != SUPPORTED_DOORBELL_VECTOR {
            if IgnoredDoorbellCounters::should_log(&self.ignored_doorbell.unsupported_vector) {
                warn!(
                    "ivshmem link {} ignored a doorbell from peer {source}: vector {} is not \
                     supported",
                    self.id,
                    doorbell.vector()
                );
            }
            return;
        }
        if usize::from(target.value()) >= usize::from(self.max_peers()) {
            if IgnoredDoorbellCounters::should_log(&self.ignored_doorbell.out_of_profile) {
                warn!(
                    "ivshmem link {} ignored a doorbell from peer {source}: target peer {target} \
                     is outside the profile of {} peers",
                    self.id,
                    self.max_peers()
                );
            }
            return;
        }
        let Some(sink) = self.attached_sink(target) else {
            return;
        };
        let event = DoorbellEvent::new(source, doorbell);
        if let Err(error) = sink.deliver(event) {
            // A sink failure is a recoverable internal problem: the write is
            // ignored and no state is rolled back.
            if IgnoredDoorbellCounters::should_log(&self.ignored_doorbell.delivery_failed) {
                warn!(
                    "ivshmem link {} ignored a doorbell from peer {source} to peer {target}: \
                     {error}",
                    self.id
                );
            }
        }
    }

    /// Returns the attached target's sink, or `None` when the doorbell must
    /// be ignored.
    fn attached_sink(&self, target: PeerId) -> Option<Arc<dyn IvshmemEventSink>> {
        let state = self.state.lock_irqsave();
        let LinkState::Active { peers, .. } = &*state else {
            return None;
        };
        let attached = matches!(
            peers.slots.get(usize::from(target.value())),
            Some(PeerSlot::Attached { .. })
        );
        let sink = if attached {
            peers.sinks.get(&target).cloned()
        } else {
            None
        };
        drop(state);
        if !attached && IgnoredDoorbellCounters::should_log(&self.ignored_doorbell.not_attached) {
            warn!(
                "ivshmem link {} ignored a doorbell to peer {target}: no endpoint is attached",
                self.id
            );
        }
        sink
    }

    /// Reserves one peer, activating an inactive lifecycle in the same state
    /// transition when necessary.
    ///
    /// The backing allocation and peer-table setup happen before the final
    /// state lock. If another caller activated the link meanwhile, this
    /// caller reserves on that lifecycle and the unused backing is dropped
    /// after releasing the lock.
    fn reserve_peer(&self, peer: PeerId) -> Result<(), IvshmemError> {
        if peer.value() >= self.profile.max_peers() {
            return Err(IvshmemError::PeerOutOfProfile {
                peer: peer.value(),
                max_peers: self.profile.max_peers(),
            });
        }

        {
            let mut state = self.state.lock_irqsave();
            if let LinkState::Active { peers, .. } = &mut *state {
                return self.reserve_slot(peers, peer);
            }
        }

        let peers = self.vacant_peers(peer)?;
        // Only the derived sections are requested: the power-of-two BAR2 size
        // exists for address decoding, not for storage. A 100-peer message-lane
        // profile therefore reserves about 154 MiB instead of 256 MiB, and the
        // reserved tail is never allocated.
        let backing = Arc::new(SharedBarBacking::try_new(
            self.profile.shared_memory_request(),
            self.provider.as_ref(),
        )?);

        let mut state = self.state.lock_irqsave();
        let active_result = match &mut *state {
            LinkState::Active { peers, .. } => Some(self.reserve_slot(peers, peer)),
            LinkState::Inactive { .. } => None,
        };
        if let Some(result) = active_result {
            drop(state);
            // Another caller activated the link meanwhile, so this candidate was
            // never published: no peer, no stage-2 plan and no doorbell ever saw
            // its addresses, and retiring it returns the storage instead of
            // keeping a never-published run quarantined.
            retire_unpublished(backing, self.id);
            return result;
        }
        let generation = match &*state {
            LinkState::Inactive { generation } => *generation,
            LinkState::Active { .. } => unreachable!("active state was handled above"),
        };
        let epochs = self.peer_epoch_snapshot();
        let published = (|| -> Result<(), IvshmemError> {
            for peer in 0..self.profile.max_peers() {
                let offset = self
                    .layout
                    .peer_epoch_offset(PeerId::new(peer), self.profile.max_peers())?;
                backing.write_u64_release(offset, epochs[usize::from(peer)])?;
            }
            Ok(())
        })();
        if let Err(error) = published {
            // The candidate never became the link's backing, so its storage goes
            // back before the failure reaches the caller.
            drop(state);
            retire_unpublished(backing, self.id);
            return Err(error);
        }
        *state = LinkState::Active {
            generation,
            backing,
            peers,
        };
        Ok(())
    }

    fn vacant_peers(&self, reserved: PeerId) -> Result<LinkPeers, IvshmemError> {
        let max_peers = self.profile.max_peers();
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(usize::from(max_peers))
            .map_err(|_| IvshmemError::AllocationFailed {
                operation: "allocate ivshmem peer table",
            })?;
        slots.resize(usize::from(max_peers), PeerSlot::Vacant);
        slots[usize::from(reserved.value())] = PeerSlot::Reserved;
        Ok(LinkPeers {
            next_attachment_generation: 0,
            slots: slots.into_boxed_slice(),
            attached: 0,
            sinks: BTreeMap::new(),
        })
    }

    fn reserve_slot(&self, peers: &mut LinkPeers, peer: PeerId) -> Result<(), IvshmemError> {
        let Some(slot) = peers.slots.get_mut(usize::from(peer.value())) else {
            return Err(IvshmemError::PeerOutOfProfile {
                peer: peer.value(),
                max_peers: self.profile.max_peers(),
            });
        };
        match slot {
            PeerSlot::Vacant => {
                *slot = PeerSlot::Reserved;
                Ok(())
            }
            // A parked slot still belongs to the release that is scrubbing it,
            // so a new configuration must not take it.
            PeerSlot::Reserved | PeerSlot::Attached { .. } | PeerSlot::Releasing => {
                Err(IvshmemError::PeerAlreadyReserved {
                    link: self.id.value(),
                    peer: peer.value(),
                })
            }
        }
    }

    fn attach_slot(&self, peer: PeerId) -> Result<u64, IvshmemError> {
        let mut state = self.state.lock_irqsave();
        let LinkState::Active { peers, .. } = &mut *state else {
            return Err(IvshmemError::PeerNotReserved {
                link: self.id.value(),
                peer: peer.value(),
            });
        };
        let index = usize::from(peer.value());
        match peers.slots.get(index) {
            Some(PeerSlot::Reserved) => {}
            Some(PeerSlot::Attached { .. }) => {
                return Err(IvshmemError::PeerAlreadyAttached {
                    link: self.id.value(),
                    peer: peer.value(),
                });
            }
            Some(PeerSlot::Vacant) | Some(PeerSlot::Releasing) | None => {
                return Err(IvshmemError::PeerNotReserved {
                    link: self.id.value(),
                    peer: peer.value(),
                });
            }
        }
        peers.next_attachment_generation = peers.next_attachment_generation.wrapping_add(1);
        peers.attached += 1;
        let generation = peers.next_attachment_generation;
        peers.slots[index] = PeerSlot::Attached { generation };
        // A re-attached slot must not keep a sink registered by a previous
        // attachment; the new endpoint registers its own sink.
        peers.sinks.remove(&peer);
        Ok(generation)
    }

    fn detach_slot(&self, peer: PeerId, attachment_generation: u64) {
        let (ended, epoch_change) = {
            let mut state = self.state.lock_irqsave();
            let current_generation = match &*state {
                LinkState::Active { generation, .. } => *generation,
                LinkState::Inactive { .. } => return,
            };
            let LinkState::Active { peers, .. } = &mut *state else {
                return;
            };
            let index = usize::from(peer.value());
            let is_current = match peers.slots.get(index) {
                Some(PeerSlot::Attached {
                    generation: current,
                }) if *current == attachment_generation => true,
                // Defensive: the attachment owns the reservation, so the final
                // release cannot run before this detach. Only the attachment
                // bookkeeping is reconciled if that invariant is ever broken.
                Some(PeerSlot::Vacant) => false,
                // A stale handle must not consume a newer attachment's count.
                Some(PeerSlot::Attached { .. })
                | Some(PeerSlot::Reserved)
                | Some(PeerSlot::Releasing)
                | None => return,
            };
            // Every attach pairs with exactly one detach: the count tracks the
            // attachment object, not the slot state.
            peers.attached = peers.attached.saturating_sub(1);
            // This attachment owns one sink entry; a stale handle must not
            // remove a newer attachment's sink.
            peers.sinks.remove(&peer);
            if is_current {
                // A stale attachment must not clear a newer attachment's state.
                // The slot returns to reserved: the shared reservation ownership
                // this attachment held keeps it until the last owner releases.
                peers.slots[index] = PeerSlot::Reserved;
            }
            if let LinkState::Active { backing, .. } = &*state {
                match self
                    .layout
                    .state_entry_offset(peer, self.profile.max_peers())
                    .and_then(|offset| backing.write_u32_release(offset, 0))
                {
                    Ok(()) => {}
                    Err(error) => warn!(
                        "ivshmem link {} could not clear peer {peer} state on detach: {error}",
                        self.id
                    ),
                }
            }
            let Ok(epoch) = self.advance_epoch(peer) else {
                warn!(
                    "ivshmem link {} could not advance peer {peer} detach epoch",
                    self.id
                );
                return;
            };
            let ended = self.maybe_deactivate(&mut state, &current_generation);
            let epoch_change = if ended.is_some() {
                None
            } else {
                match self.publish_epoch_change(&state, peer, epoch) {
                    Ok(sinks) => Some((sinks, epoch)),
                    Err(error) => {
                        warn!(
                            "ivshmem link {} could not publish peer {peer} detach epoch {epoch}: \
                             {error}",
                            self.id
                        );
                        None
                    }
                }
            };
            (ended, epoch_change)
        };
        self.prune_if_idle();
        if let Some(backing) = ended {
            backing.zero();
        }
        if let Some((sinks, epoch)) = epoch_change {
            self.notify_epoch_change(sinks, peer, epoch);
        }
    }

    /// Returns the slot of its last released owner to vacant.
    ///
    /// Runs once every owner of the reservation dropped, that is, the
    /// configuration identity and any attachment derived from it. The slot keeps
    /// nothing from the ended reservation: its state entry is cleared, the
    /// owner's output payload is zeroed, and the host-owned epoch advances
    /// before survivors are notified. The slot then becomes vacant in the same
    /// lifecycle, so a restarted configuration reuses the link and the shared
    /// backing instead of recreating both.
    ///
    /// Clearing one output section can span many pages, so it runs with the
    /// lifecycle lock released: the slot is parked first, and only a completed
    /// scrub plus a published epoch makes it reusable again. A failed scrub or
    /// epoch publish keeps the slot parked instead of handing a slot that still
    /// carries the previous tenant's bytes to the next configuration.
    fn release_slot(&self, peer: PeerId) {
        self.release_slot_with_clear(peer, |backing, output| {
            backing.zero_range(output.offset(), output.size())
        });
    }

    /// Runs one slot release with an injected payload clear.
    ///
    /// `clear` is consumed exactly once by the one release that parked the
    /// slot, and it runs outside every lifecycle lock. Injecting it keeps the
    /// unlocked scrub window observable without any process-wide test state.
    fn release_slot_with_clear<C>(&self, peer: PeerId, clear: C)
    where
        C: FnOnce(&SharedBarBacking, SectionDesc) -> Result<(), IvshmemError>,
    {
        // Park: detach the slot from its ended reservation under the lock.
        let (generation, backing) = {
            let mut state = self.state.lock_irqsave();
            let generation = match &*state {
                LinkState::Active { generation, .. } => *generation,
                LinkState::Inactive { .. } => return,
            };
            let LinkState::Active { peers, backing, .. } = &mut *state else {
                return;
            };
            let index = usize::from(peer.value());
            match peers.slots.get(index) {
                Some(PeerSlot::Reserved) => {}
                // The last owner can only drop after every attachment detached,
                // so an attached slot is not this release's to reclaim.
                Some(PeerSlot::Attached { .. }) => {
                    warn!(
                        "ivshmem link {} refused to release peer {peer}: an endpoint is still \
                         attached",
                        self.id
                    );
                    return;
                }
                // A repeated release must not clear a newer reservation, and a
                // release already in flight owns the scrub of its parked slot.
                Some(PeerSlot::Vacant) | Some(PeerSlot::Releasing) | None => return,
            }
            // Parking comes first: nothing may reserve, attach or deliver to
            // this slot while its payload is still being cleared.
            peers.slots[index] = PeerSlot::Releasing;
            let backing = Arc::clone(backing);
            // The state entry is one host-owned word, so it is cleared under
            // the lock: the ended reservation must stop advertising itself
            // before the payload scrub opens the window.
            if let Err(error) = self
                .layout
                .state_entry_offset(peer, self.profile.max_peers())
                .and_then(|offset| backing.write_u32_release(offset, 0))
            {
                warn!(
                    "ivshmem link {} could not clear peer {peer} state on release: {error}; the \
                     slot stays unusable",
                    self.id
                );
                return;
            }
            (generation, backing)
        };

        // Scrub: this peer's private output payload, outside every lock. The
        // output section is its private write area, so clearing it prevents a
        // later owner of the slot from observing the previous tenant's bytes.
        let Some(output) = self
            .layout
            .outputs()
            .get(usize::from(peer.value()))
            .copied()
        else {
            warn!(
                "ivshmem link {} has no output section for peer {peer}; the slot stays unusable",
                self.id
            );
            return;
        };
        if let Err(error) = clear(&backing, output) {
            warn!(
                "ivshmem link {} could not clear peer {peer} output payload on release: {error}; \
                 the slot stays unusable",
                self.id
            );
            return;
        }

        // Complete: prove this call still owns the parked slot, publish the
        // epoch, and only then make the slot reusable again.
        let (ended, epoch_change) = {
            let mut state = self.state.lock_irqsave();
            {
                let LinkState::Active {
                    generation: current,
                    backing: current_backing,
                    peers,
                } = &*state
                else {
                    warn!(
                        "ivshmem link {} lost the release of peer {peer}: the lifecycle already \
                         ended",
                        self.id
                    );
                    return;
                };
                if *current != generation || !Arc::ptr_eq(current_backing, &backing) {
                    warn!(
                        "ivshmem link {} lost the release of peer {peer}: the lifecycle changed \
                         while its payload was cleared",
                        self.id
                    );
                    return;
                }
                if !matches!(
                    peers.slots.get(usize::from(peer.value())),
                    Some(PeerSlot::Releasing)
                ) {
                    warn!(
                        "ivshmem link {} no longer owns the parked slot of peer {peer}",
                        self.id
                    );
                    return;
                }
            }
            let epoch = match self.advance_epoch(peer) {
                Ok(epoch) => epoch,
                Err(error) => {
                    warn!(
                        "ivshmem link {} could not advance peer {peer} release epoch: {error}; \
                         the slot stays unusable",
                        self.id
                    );
                    return;
                }
            };
            // The epoch is published while the slot is still parked, so a
            // failure can never hand a slot with a stale epoch to the next
            // configuration.
            let epoch_change = match self.publish_epoch_change(&state, peer, epoch) {
                Ok(sinks) => Some((sinks, epoch)),
                Err(error) => {
                    warn!(
                        "ivshmem link {} could not publish peer {peer} release epoch {epoch}: \
                         {error}; the slot stays unusable",
                        self.id
                    );
                    return;
                }
            };
            if let LinkState::Active { peers, .. } = &mut *state
                && let Some(slot) = peers.slots.get_mut(usize::from(peer.value()))
            {
                *slot = PeerSlot::Vacant;
            }
            let ended = self.maybe_deactivate(&mut state, &generation);
            // An ended lifecycle stops publishing to its backing, so no survivor
            // can observe this epoch through it.
            let epoch_change = if ended.is_some() { None } else { epoch_change };
            (ended, epoch_change)
        };
        self.prune_if_idle();
        if let Some(backing) = ended {
            backing.zero();
        }
        if let Some((sinks, epoch)) = epoch_change {
            self.notify_epoch_change(sinks, peer, epoch);
        }
    }

    /// Drops this link's registry entry once nothing but this call owns it.
    ///
    /// Called after the lifecycle locks are released: the registry lock is
    /// outer to the link state lock, so pruning must not run underneath it.
    fn prune_if_idle(&self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        table.prune_idle_entry(self.id);
    }

    /// Releases the backing of a link that never became visible in a registry.
    ///
    /// Only a configuration candidate that lost the activation race reaches
    /// this: no peer is attached, no stage-2 plan exists and no doorbell was
    /// delivered, so the storage may go back instead of being kept behind a link
    /// object that is about to drop.
    fn retire_unpublished_backing(&self) {
        let backing = {
            let mut state = self.state.lock_irqsave();
            match core::mem::replace(
                &mut *state,
                LinkState::Inactive {
                    generation: LinkGeneration::initial(),
                },
            ) {
                LinkState::Active { backing, .. } => Some(backing),
                LinkState::Inactive { .. } => None,
            }
        };
        if let Some(backing) = backing {
            retire_unpublished(backing, self.id);
        }
    }

    fn advance_epoch(&self, peer: PeerId) -> Result<u64, IvshmemError> {
        if peer.value() >= self.profile.max_peers() {
            return Err(IvshmemError::PeerOutOfProfile {
                peer: peer.value(),
                max_peers: self.profile.max_peers(),
            });
        }
        let mut epochs = self.peer_epochs.lock_irqsave();
        let epoch = epochs[usize::from(peer.value())].wrapping_add(1);
        epochs[usize::from(peer.value())] = if epoch == 0 { 1 } else { epoch };
        Ok(epochs[usize::from(peer.value())])
    }

    fn peer_epoch_snapshot(&self) -> [u64; PEER_SLOT_CAPACITY] {
        *self.peer_epochs.lock_irqsave()
    }

    fn publish_epoch_change(
        &self,
        state: &LinkState,
        peer: PeerId,
        epoch: u64,
    ) -> Result<SinkBatch, IvshmemError> {
        let LinkState::Active { backing, peers, .. } = state else {
            return Ok(SinkBatch::new());
        };
        let offset = self
            .layout
            .peer_epoch_offset(peer, self.profile.max_peers())?;
        backing.write_u64_release(offset, epoch)?;
        Ok(Self::surviving_sinks(peers, peer))
    }

    fn surviving_sinks(peers: &LinkPeers, source: PeerId) -> SinkBatch {
        let mut sinks = SinkBatch::new();
        for (peer, sink) in &peers.sinks {
            if *peer != source
                && matches!(
                    peers.slots.get(usize::from(peer.value())),
                    Some(PeerSlot::Attached { .. })
                )
            {
                sinks.push(Arc::clone(sink));
            }
        }
        sinks
    }

    fn notify_epoch_change(&self, sinks: SinkBatch, peer: PeerId, epoch: u64) {
        for sink in sinks.iter() {
            if let Err(error) = sink.peer_epoch_changed(peer, epoch)
                && IgnoredDoorbellCounters::should_log(&self.ignored_doorbell.delivery_failed)
            {
                warn!(
                    "ivshmem link {} could not notify a survivor about peer {peer} epoch {epoch}: \
                     {error}",
                    self.id
                );
            }
        }
    }

    /// Ends the lifecycle when the last reservation and attachment are gone:
    /// the backing is detached for zeroing outside the lifecycle lock, the
    /// peer table resets for the next lifecycle, and the generation advances.
    ///
    /// The detached backing is never released here. Its frames may still be
    /// reachable through a guest stage-2 mapping that the control side has not
    /// observed to be retired, so the storage stays with its owner until the
    /// control side retires it with that evidence.
    fn maybe_deactivate(
        &self,
        state: &mut LinkState,
        generation: &LinkGeneration,
    ) -> Option<Arc<SharedBarBacking>> {
        let lifecycle_ended = match &mut *state {
            LinkState::Active { peers, .. } => {
                peers.attached == 0
                    && peers
                        .slots
                        .iter()
                        .all(|slot| matches!(slot, PeerSlot::Vacant))
            }
            LinkState::Inactive { .. } => false,
        };
        if lifecycle_ended {
            let previous = core::mem::replace(
                state,
                LinkState::Inactive {
                    generation: generation.next(),
                },
            );
            let LinkState::Active { backing, .. } = previous else {
                unreachable!("lifecycle state changed while its lock was held")
            };
            Some(backing)
        } else {
            None
        }
    }
}

/// Returns a link backing candidate that was never published to its provider.
///
/// Only a construction failure and the loser of an activation race reach this
/// path: no peer, no doorbell and no stage-2 plan ever received the candidate's
/// addresses, so nothing can still reach the bytes and the storage may go back.
/// A published backing never comes here, because only the control side may give
/// one back with the retirement evidence for every guest mapping and device
/// transaction.
fn retire_unpublished(backing: Arc<SharedBarBacking>, link: LinkId) {
    let Ok(backing) = Arc::try_unwrap(backing) else {
        warn!(
            "ivshmem link {link} kept a never-published backing candidate: another owner still \
             holds it"
        );
        return;
    };
    // SAFETY: this call created the candidate and never made it the link's
    // backing, so no peer, plan, vCPU or device ever reached its bytes.
    if let Err(error) = unsafe { backing.retire() } {
        warn!("ivshmem link {link} could not retire a never-published backing candidate: {error}");
    }
}

impl fmt::Debug for IvshmemLink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IvshmemLink")
            .field("id", &self.id)
            .field("max_peers", &self.profile.max_peers())
            .finish_non_exhaustive()
    }
}

/// Shared ownership of one reserved peer slot.
///
/// The configuration identity and every runtime attachment hold this value, so
/// the slot stays reserved for exactly as long as one of them lives: a device
/// model that drops its [`PeerReservation`] while an endpoint is still attached
/// cannot hand the peer id to another configuration. The last owner releases
/// the slot, which clears its state entry and private output payload, advances
/// its host-owned epoch, and returns the slot to vacant.
struct PeerReservationInner {
    link: Arc<IvshmemLink>,
    peer: PeerId,
}

impl Drop for PeerReservationInner {
    fn drop(&mut self) {
        self.link.release_slot(self.peer);
    }
}

/// Exclusive configuration identity of one `(link, peer)` pair.
///
/// The endpoint model owns the reservation for the VM lifetime. A live
/// [`PeerAttachment`] shares the same ownership, so dropping this handle while
/// an endpoint is attached defers the release until that endpoint detaches.
pub struct PeerReservation {
    inner: Arc<PeerReservationInner>,
}

impl PeerReservation {
    /// Returns the link this reservation belongs to.
    pub fn link(&self) -> &Arc<IvshmemLink> {
        &self.inner.link
    }

    /// Returns the reserved peer identity.
    pub fn peer_id(&self) -> PeerId {
        self.inner.peer
    }

    /// Attaches one runtime endpoint to the reserved peer.
    ///
    /// Bundle registration may fail and retry, so attaching stays available
    /// after a previous attachment dropped; only one attachment may exist at
    /// a time.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::PeerAlreadyAttached`] while another endpoint is
    /// still attached.
    pub fn attach(&self) -> Result<PeerAttachment, IvshmemError> {
        let generation = self.inner.link.attach_slot(self.inner.peer)?;
        Ok(PeerAttachment {
            reservation: Arc::clone(&self.inner),
            generation,
        })
    }
}

impl fmt::Debug for PeerReservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PeerReservation")
            .field("link", &self.inner.link.id())
            .field("peer", &self.inner.peer)
            .finish()
    }
}

/// Runtime binding of one endpoint to its reserved peer slot.
pub struct PeerAttachment {
    /// Keeps the reserved slot owned for this attachment's whole lifetime.
    reservation: Arc<PeerReservationInner>,
    generation: u64,
}

impl PeerAttachment {
    /// Returns the attached link.
    pub fn link(&self) -> &Arc<IvshmemLink> {
        &self.reservation.link
    }

    /// Returns the attached peer identity.
    pub fn peer_id(&self) -> PeerId {
        self.reservation.peer
    }

    /// Returns whether this attachment still owns the current peer slot.
    ///
    /// The attachment holds the reservation ownership, so only a loss of the
    /// link lifecycle makes a live handle stale. Stale handles must not publish
    /// resets or epochs.
    pub fn is_current(&self) -> bool {
        let state = self.reservation.link.state.lock_irqsave();
        let LinkState::Active { peers, .. } = &*state else {
            return false;
        };
        matches!(
            peers.slots.get(usize::from(self.reservation.peer.value())),
            Some(PeerSlot::Attached { generation }) if *generation == self.generation
        )
    }

    /// Clears and resets this exact attachment generation.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::PeerNotReserved`] when this attachment is stale
    /// or the link is no longer active.
    pub fn reset(&self) -> Result<(), IvshmemError> {
        self.reservation
            .link
            .reset_peer(self.reservation.peer, self.generation)
    }

    /// Registers this peer's event sink on the attached link.
    ///
    /// The sink receives doorbells addressed to this peer. Re-attaching a
    /// slot drops any sink left by a previous attachment, so endpoints must
    /// register the sink on every build.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::PeerNotReserved`] when this attachment is no
    /// longer the current generation of its peer slot.
    pub fn set_event_sink(&self, sink: Arc<dyn IvshmemEventSink>) -> Result<(), IvshmemError> {
        let mut state = self.reservation.link.state.lock_irqsave();
        let LinkState::Active { peers, .. } = &mut *state else {
            return Err(IvshmemError::PeerNotReserved {
                link: self.reservation.link.id.value(),
                peer: self.reservation.peer.value(),
            });
        };
        match peers.slots.get(usize::from(self.reservation.peer.value())) {
            Some(PeerSlot::Attached { generation }) if *generation == self.generation => {}
            _ => {
                return Err(IvshmemError::PeerNotReserved {
                    link: self.reservation.link.id.value(),
                    peer: self.reservation.peer.value(),
                });
            }
        }
        peers.sinks.insert(self.reservation.peer, sink);
        Ok(())
    }
}

impl Drop for PeerAttachment {
    fn drop(&mut self) {
        self.reservation
            .link
            .detach_slot(self.reservation.peer, self.generation);
    }
}

impl fmt::Debug for PeerAttachment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PeerAttachment")
            .field("link", &self.reservation.link.id())
            .field("peer", &self.reservation.peer)
            .finish()
    }
}

/// Process-level owner of every ivshmem link.
///
/// The AxVisor assembly creates exactly one registry and injects it into all
/// VM configuration builds. Locking stays on the configuration path with the
/// `registry -> link` order; runtime BAR access never touches the registry.
pub struct IvshmemLinkRegistry {
    table: Arc<LinkTable>,
    provider: Arc<dyn SharedMemoryProvider>,
}

/// One registry-wide link index.
///
/// The table is shared with every link it owns so a link that returns to idle
/// can drop its own entry under the same lock that guards lookups. That keeps
/// the process-level registry bounded by the number of live links instead of
/// every link id ever configured.
struct LinkTable {
    links: RawSpinLock<BTreeMap<LinkId, Arc<IvshmemLink>>>,
}

impl LinkTable {
    /// Removes one idle entry whose only owners are this table and the calling
    /// link.
    ///
    /// The caller must not hold the link state lock: this method takes the
    /// table lock first and then inspects the link, matching the documented
    /// `registry -> link` order. Any extra `Arc` owner - a live reservation, an
    /// attachment, or a concurrent lookup that already cloned the entry -
    /// keeps the entry, so a busy link is never removed.
    fn prune_idle_entry(&self, id: LinkId) {
        let removed = {
            let mut links = self.links.lock_irqsave();
            let Some(entry) = links.get(&id) else {
                return;
            };
            // The calling link holds one strong reference and this table holds
            // the other; any further owner belongs to a live configuration.
            if Arc::strong_count(entry) != 2 || !entry.is_idle() {
                return;
            }
            links.remove(&id)
        };
        // The entry is dropped outside the registry lock so its provider and
        // epoch fields cannot run user code while lookups are blocked.
        drop(removed);
    }
}

impl IvshmemLinkRegistry {
    /// Creates an empty registry over the given shared-memory provider.
    ///
    /// Every link created through this registry requests its shared memory
    /// through `provider`; the provider must outlive all links, which the
    /// registry guarantees by holding one clone itself.
    pub fn new(provider: Arc<dyn SharedMemoryProvider>) -> Self {
        Self {
            table: Arc::new(LinkTable {
                links: RawSpinLock::new(BTreeMap::new()),
            }),
            provider,
        }
    }

    /// Reserves one peer of the named link, creating the link on first use.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::PeerOutOfProfile`] for peers outside the link
    /// profile, [`IvshmemError::PeerAlreadyReserved`] when another
    /// configuration holds the slot, and [`IvshmemError::AllocationFailed`]
    /// when the link backing cannot be allocated.
    pub fn reserve(&self, link_id: u32, peer_id: u16) -> Result<PeerReservation, IvshmemError> {
        self.reserve_with_profile(link_id, peer_id, LinkProfile::baseline())
    }

    /// Reserves one peer, checking `profile` against the link's profile.
    ///
    /// The first reservation of a link fixes its profile; later reservations
    /// must match exactly.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::LinkProfileMismatch`] when the profile differs,
    /// in addition to the existing `reserve()` error set.
    pub fn reserve_with_profile(
        &self,
        link_id: u32,
        peer_id: u16,
        profile: LinkProfile,
    ) -> Result<PeerReservation, IvshmemError> {
        let id = LinkId::new(link_id);
        let peer = PeerId::new(peer_id);
        if peer.value() >= profile.max_peers() {
            return Err(IvshmemError::PeerOutOfProfile {
                peer: peer.value(),
                max_peers: profile.max_peers(),
            });
        }
        let check_profile = |link: &Arc<IvshmemLink>| {
            if link.profile() == profile {
                return Ok(());
            }
            Err(IvshmemError::LinkProfileMismatch {
                link: link_id,
                detail: alloc::format!(
                    "existing profile is {link_profile:?}, requested {requested:?}",
                    link_profile = link.profile(),
                    requested = profile
                ),
            })
        };
        let existing = {
            let links = self.table.links.lock_irqsave();
            links.get(&id).cloned()
        };
        if let Some(link) = existing {
            check_profile(&link)?;
            link.reserve_peer(peer)?;
            return Ok(PeerReservation {
                inner: Arc::new(PeerReservationInner { link, peer }),
            });
        }

        // A new link becomes visible only after its first backing and peer
        // reservation are valid. An allocation failure therefore leaves no
        // frozen profile in the registry and a later call may retry.
        let candidate = Arc::new(IvshmemLink::new(
            id,
            profile,
            Arc::clone(&self.provider),
            &self.table,
        )?);
        candidate.reserve_peer(peer)?;
        let (link, lost_candidate) = {
            let mut links = self.table.links.lock_irqsave();
            match links.get(&id).cloned() {
                Some(link) => (link, Some(candidate)),
                None => {
                    links.insert(id, Arc::clone(&candidate));
                    (candidate, None)
                }
            }
        };
        if let Some(candidate) = lost_candidate {
            // This candidate lost the activation race and never becomes visible
            // in the registry, so its backing was never published to a peer or a
            // plan: drain it before the profile check may drop the link.
            candidate.retire_unpublished_backing();
            check_profile(&link)?;
            link.reserve_peer(peer)?;
        }
        Ok(PeerReservation {
            inner: Arc::new(PeerReservationInner { link, peer }),
        })
    }

    /// Returns the number of links currently registered.
    #[cfg(test)]
    fn registered_links(&self) -> usize {
        self.table.links.lock_irqsave().len()
    }
}

impl fmt::Debug for IvshmemLinkRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IvshmemLinkRegistry")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use core::{cell::RefCell, sync::atomic::AtomicBool};
    use std::sync::Mutex;

    use super::*;
    use crate::ivshmem::{
        IvshmemRegisters, SHARED_MEMORY_SIZE,
        backing::{TestMemoryProvider, test_provider},
    };

    const MAX_PEERS: u16 = 2;

    fn registry() -> IvshmemLinkRegistry {
        IvshmemLinkRegistry::new(test_provider())
    }

    /// Records every delivered event for routing assertions.
    struct EventRecorder {
        doorbells: Mutex<Vec<DoorbellEvent>>,
        epochs: Mutex<Vec<(PeerId, u64)>>,
    }

    impl EventRecorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                doorbells: Mutex::new(Vec::new()),
                epochs: Mutex::new(Vec::new()),
            })
        }

        fn events(&self) -> Vec<DoorbellEvent> {
            self.doorbells.lock().unwrap().clone()
        }

        fn epochs(&self) -> Vec<(PeerId, u64)> {
            self.epochs.lock().unwrap().clone()
        }
    }

    impl IvshmemEventSink for EventRecorder {
        fn deliver(&self, event: DoorbellEvent) -> Result<(), IvshmemError> {
            self.doorbells.lock().unwrap().push(event);
            Ok(())
        }

        fn peer_epoch_changed(&self, peer: PeerId, epoch: u64) -> Result<(), IvshmemError> {
            self.epochs.lock().unwrap().push((peer, epoch));
            Ok(())
        }
    }

    /// Mirrors the adapter sink: doorbells merge into one event-status bit.
    struct RegisterSink(Mutex<IvshmemRegisters>);

    impl RegisterSink {
        fn pending(&self) -> u32 {
            self.0
                .lock()
                .unwrap()
                .read(
                    crate::ivshmem::EVENT_STATUS_OFFSET,
                    PeerId::new(0),
                    crate::ivshmem::LinkProfile::baseline(),
                )
                .unwrap()
        }
    }

    impl IvshmemEventSink for RegisterSink {
        fn deliver(&self, event: DoorbellEvent) -> Result<(), IvshmemError> {
            self.0.lock().unwrap().record_doorbell(event.source());
            Ok(())
        }

        fn peer_epoch_changed(&self, _peer: PeerId, _epoch: u64) -> Result<(), IvshmemError> {
            self.0.lock().unwrap().record_epoch_change();
            Ok(())
        }
    }

    /// A sink that always fails, for the ignored-delivery path.
    struct FailingSink;

    impl IvshmemEventSink for FailingSink {
        fn deliver(&self, _event: DoorbellEvent) -> Result<(), IvshmemError> {
            Err(IvshmemError::EventDeliveryFailed {
                operation: "record doorbell event",
                detail: "test sink refused the event".into(),
            })
        }
    }

    /// Probes whether the link lifecycle lock is held while the sink runs.
    struct LockProbeSink {
        link: Arc<IvshmemLink>,
        lock_observed: AtomicBool,
    }

    impl IvshmemEventSink for LockProbeSink {
        fn deliver(&self, _event: DoorbellEvent) -> Result<(), IvshmemError> {
            self.lock_observed
                .store(self.link.state.is_locked(), Ordering::Relaxed);
            Ok(())
        }

        fn peer_epoch_changed(&self, _peer: PeerId, _epoch: u64) -> Result<(), IvshmemError> {
            self.lock_observed
                .store(self.link.state.is_locked(), Ordering::Relaxed);
            Ok(())
        }
    }

    /// Checks that the epoch is already visible and both link locks are free
    /// when a lifecycle notification reaches a survivor.
    struct EpochPublishProbe {
        link: Arc<IvshmemLink>,
        offset: u64,
        published: AtomicBool,
        lock_observed: AtomicBool,
    }

    impl IvshmemEventSink for EpochPublishProbe {
        fn deliver(&self, _event: DoorbellEvent) -> Result<(), IvshmemError> {
            Ok(())
        }

        fn peer_epoch_changed(&self, _peer: PeerId, epoch: u64) -> Result<(), IvshmemError> {
            self.lock_observed.store(
                self.link.state.is_locked() || self.link.peer_epochs.is_locked(),
                Ordering::Relaxed,
            );
            self.published.store(
                self.link
                    .backing()
                    .ok()
                    .and_then(|backing| backing.read_u64_acquire(self.offset).ok())
                    == Some(epoch),
                Ordering::Relaxed,
            );
            Ok(())
        }
    }

    fn doorbell(target: u16, vector: u16) -> Doorbell {
        Doorbell::from_write(((target as u32) << 16) | vector as u32)
    }

    fn attached_pair() -> (PeerReservation, PeerReservation) {
        let registry = registry();
        let peer0 = registry.reserve(1, 0).unwrap();
        let peer1 = registry.reserve(1, 1).unwrap();
        (peer0, peer1)
    }

    /// Returns the current slot state of `peer` as seen under the link lock.
    fn slot_of(state: &LinkState, peer: PeerId) -> Option<PeerSlot> {
        match state {
            LinkState::Active { peers, .. } => peers.slots.get(usize::from(peer.value())).copied(),
            LinkState::Inactive { .. } => None,
        }
    }

    #[test]
    fn reserves_both_peers_of_one_link() {
        let registry = registry();
        let peer0 = registry.reserve(1, 0).unwrap();
        let peer1 = registry.reserve(1, 1).unwrap();
        assert!(Arc::ptr_eq(peer0.link(), peer1.link()));
        assert_eq!(peer0.link().max_peers(), MAX_PEERS);
        assert_eq!(peer0.link().bar2_size(), SHARED_MEMORY_SIZE);
    }

    #[test]
    fn rejects_duplicate_reservations_and_out_of_profile_peers() {
        let registry = registry();
        let _peer0 = registry.reserve(1, 0).unwrap();
        assert_eq!(
            registry.reserve(1, 0).unwrap_err(),
            IvshmemError::PeerAlreadyReserved { link: 1, peer: 0 }
        );
        assert_eq!(
            registry.reserve(1, 2).unwrap_err(),
            IvshmemError::PeerOutOfProfile {
                peer: 2,
                max_peers: MAX_PEERS
            }
        );
    }

    #[test]
    fn maximum_advertised_peer_count_fits_in_bar2() {
        let profile = LinkProfile::new(MAX_PEERS_LIMIT, 0, 0x1000).unwrap();
        let registry = registry();
        let last = registry
            .reserve_with_profile(3, MAX_PEERS_LIMIT - 1, profile)
            .unwrap();
        assert_eq!(last.link().max_peers(), MAX_PEERS_LIMIT);
        assert_eq!(last.link().bar2_size(), SHARED_MEMORY_SIZE);
        assert!(LinkProfile::new(MAX_PEERS_LIMIT + 1, 0, 0x1000).is_err());
    }

    #[test]
    fn shares_backing_across_reservations_and_isolates_links() {
        let registry = registry();
        let peer0 = registry.reserve(1, 0).unwrap();
        let peer1 = registry.reserve(1, 1).unwrap();
        let other = registry.reserve(2, 0).unwrap();
        peer0
            .link()
            .backing()
            .unwrap()
            .write(0x40, 8, 0x1234)
            .unwrap();
        assert_eq!(
            peer1.link().backing().unwrap().read(0x40, 8).unwrap(),
            0x1234
        );
        assert_eq!(other.link().backing().unwrap().read(0x40, 8).unwrap(), 0);
        assert!(!Arc::ptr_eq(peer0.link(), other.link()));
    }

    #[test]
    fn a_finished_lifecycle_zeroes_its_backing_and_reallocates_it() {
        let provider = Arc::new(TestMemoryProvider::default());
        let registry = IvshmemLinkRegistry::new(provider.clone());
        let peer = registry.reserve(1, 0).unwrap();
        let stale = peer.link().backing().unwrap();
        stale.write(0, 4, 0xa5a5_a5a5).unwrap();
        drop(peer);
        assert_eq!(stale.read(0, 4).unwrap(), 0);

        let recreated = registry.reserve(1, 0).unwrap();
        let fresh = recreated.link().backing().unwrap();
        assert!(!Arc::ptr_eq(&stale, &fresh));
        stale.write(0x40, 8, 0x1111_2222_3333_4444).unwrap();
        assert_eq!(fresh.read(0x40, 8).unwrap(), 0);
        fresh.write(0x80, 8, 0x5555_6666_7777_8888).unwrap();
        assert_eq!(stale.read(0x80, 8).unwrap(), 0);
        assert_eq!(provider.live_allocations(), 2);
        drop(stale);
        assert_eq!(provider.live_allocations(), 1);
        drop(recreated);
        assert_eq!(provider.live_allocations(), 1);
        drop(fresh);
        assert_eq!(provider.live_allocations(), 0);
    }

    #[test]
    fn a_released_slot_is_immediately_reusable() {
        let registry = registry();
        let peer0 = registry.reserve(1, 0).unwrap();
        let peer1 = registry.reserve(1, 1).unwrap();
        drop(peer0);
        // The surviving peer keeps the link alive.
        assert!(registry.reserve(1, 1).is_err());

        let reused = registry.reserve(1, 0).unwrap();
        assert!(Arc::ptr_eq(reused.link(), peer1.link()));
        assert_eq!(reused.peer_id().value(), 0);
        assert_eq!(reused.link().max_peers(), MAX_PEERS);

        drop(peer1);
        drop(reused);
        assert_eq!(registry.registered_links(), 0);
    }

    #[test]
    fn attach_toggles_the_peer_slot() {
        let registry = registry();
        let reservation = registry.reserve(1, 0).unwrap();
        let attachment = reservation.attach().unwrap();
        assert_eq!(
            reservation.attach().unwrap_err(),
            IvshmemError::PeerAlreadyAttached { link: 1, peer: 0 }
        );
        assert_eq!(attachment.peer_id().value(), 0);
        assert_eq!(attachment.link().id().value(), 1);
        drop(attachment);
        // Bundle retries reuse the same reservation.
        let retried = reservation.attach().unwrap();
        drop(retried);
    }

    #[test]
    fn releasing_a_slot_clears_its_entry_payload_and_advances_its_epoch() {
        let registry = registry();
        let peer0 = registry.reserve(1, 0).unwrap();
        let peer1 = registry.reserve(1, 1).unwrap();
        let attachment1 = peer1.attach().unwrap();
        let sink1 = EventRecorder::new();
        attachment1.set_event_sink(sink1.clone()).unwrap();

        let link = Arc::clone(peer0.link());
        let peer0_id = peer0.peer_id();
        let epoch_offset = link
            .layout()
            .peer_epoch_offset(peer0_id, link.max_peers())
            .unwrap();
        let output = link.layout().outputs()[usize::from(peer0_id.value())];
        let initial_epoch = link
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        link.publish_state(peer0_id, 0x1111).unwrap();
        link.backing()
            .unwrap()
            .write(output.offset(), 8, 0xdead_beef_dead_beef)
            .unwrap();

        drop(peer0);

        // The surviving reservation keeps the link active, so every release
        // side effect is visible through the same backing.
        let backing = link.backing().unwrap();
        assert_eq!(backing.read(0, 4).unwrap(), 0);
        assert_eq!(backing.read(output.offset(), 8).unwrap(), 0);
        assert_eq!(
            backing.read_u64_acquire(epoch_offset).unwrap(),
            initial_epoch + 1
        );
        assert_eq!(sink1.epochs(), vec![(peer0_id, initial_epoch + 1)]);
        // The first 8 KiB section is peer 1's own output and stays untouched.
        assert_eq!(backing.read(0x8000, 8).unwrap(), 0);

        // The slot is vacant again inside the same link lifetime.
        let reused = registry.reserve(1, 0).unwrap();
        assert!(Arc::ptr_eq(reused.link(), &link));
        assert_eq!(registry.registered_links(), 1);
    }

    /// Proves the unlocked scrub window of one slot release.
    ///
    /// The injected clear runs inside the production release control flow,
    /// right before the payload is zeroed, so its assertions observe the exact
    /// state the unlocked scrub leaves behind: the lifecycle lock is free, the
    /// parked slot is neither reservable nor deliverable, other peers keep
    /// making progress, and the epoch is still unpublished while the payload is
    /// dirty. Only the completed scrub publishes the epoch and makes the slot
    /// reusable again.
    #[test]
    fn a_released_slot_is_parked_while_its_payload_clears_outside_the_lock() {
        const LINK_ID: u32 = 0x51ee;
        let registry = registry();
        let profile = LinkProfile::new(3, 0, 0x2000).unwrap();
        let peer0 = registry.reserve_with_profile(LINK_ID, 0, profile).unwrap();
        let peer1 = registry.reserve_with_profile(LINK_ID, 1, profile).unwrap();
        let attachment1 = peer1.attach().unwrap();
        let sink1 = EventRecorder::new();
        attachment1.set_event_sink(sink1.clone()).unwrap();

        let link = Arc::clone(peer0.link());
        let peer0_id = peer0.peer_id();
        let max_peers = link.max_peers();
        let epoch_offset = link
            .layout()
            .peer_epoch_offset(peer0_id, max_peers)
            .unwrap();
        let state_offset = link
            .layout()
            .state_entry_offset(peer0_id, max_peers)
            .unwrap();
        let output = link.layout().outputs()[usize::from(peer0_id.value())];
        let initial_epoch = link
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        let stale_payload = 0xdead_beef_dead_beef;
        link.publish_state(peer0_id, 0x1111).unwrap();
        link.backing()
            .unwrap()
            .write(output.offset(), 8, stale_payload)
            .unwrap();

        // The reservation that normally releases this slot stays alive, so this
        // call drives the release control flow directly.
        let progressed = RefCell::new(None);
        link.release_slot_with_clear(peer0_id, |backing, output| {
            // The lifecycle lock is free while the payload is still dirty.
            let state = link
                .state
                .try_lock_irqsave()
                .expect("clearing the payload must not hold the lifecycle lock");
            assert!(matches!(
                slot_of(&state, peer0_id),
                Some(PeerSlot::Releasing)
            ));
            drop(state);
            // The old state entry is gone, but the payload and the epoch still
            // describe the ended reservation: the epoch is published only after
            // the scrub.
            assert_eq!(backing.read(state_offset, 4).unwrap(), 0);
            assert_eq!(backing.read(output.offset(), 8).unwrap(), stale_payload);
            assert_eq!(
                backing.read_u64_acquire(epoch_offset).unwrap(),
                initial_epoch
            );
            // The parked slot cannot be taken by a new configuration.
            assert_eq!(
                registry
                    .reserve_with_profile(LINK_ID, 0, profile)
                    .unwrap_err(),
                IvshmemError::PeerAlreadyReserved {
                    link: LINK_ID,
                    peer: 0
                }
            );
            // Every other peer of the same link keeps making progress.
            let peer2 = registry.reserve_with_profile(LINK_ID, 2, profile).unwrap();
            let attachment2 = peer2.attach().unwrap();
            let sink2 = EventRecorder::new();
            attachment2.set_event_sink(sink2.clone()).unwrap();
            link.deliver_doorbell(peer1.peer_id(), doorbell(2, 0));
            assert_eq!(sink2.events().len(), 1);
            // The parked slot has no endpoint, so a doorbell to it stays a
            // no-op.
            link.deliver_doorbell(peer1.peer_id(), doorbell(0, 0));
            assert!(sink1.events().is_empty());
            *progressed.borrow_mut() = Some((peer2, attachment2));
            backing.zero_range(output.offset(), output.size())
        });

        let (peer2, attachment2) = progressed
            .into_inner()
            .expect("the release window reserved another peer");
        let backing = link.backing().unwrap();
        assert_eq!(backing.read(state_offset, 4).unwrap(), 0);
        assert_eq!(backing.read(output.offset(), 8).unwrap(), 0);
        assert_eq!(
            backing
                .read(output.offset() + output.size() - 8, 8)
                .unwrap(),
            0
        );
        assert_eq!(
            backing.read_u64_acquire(epoch_offset).unwrap(),
            initial_epoch + 1
        );
        assert_eq!(sink1.epochs(), vec![(peer0_id, initial_epoch + 1)]);
        assert!(!link.state.is_locked());

        // The handle that outlived its manual release finds the slot vacant and
        // changes nothing.
        drop(peer0);
        assert_eq!(
            backing.read_u64_acquire(epoch_offset).unwrap(),
            initial_epoch + 1
        );

        // The slot is reusable inside the same lifecycle and starts clean.
        let reused = registry.reserve_with_profile(LINK_ID, 0, profile).unwrap();
        assert!(Arc::ptr_eq(reused.link(), &link));
        assert_eq!(link.backing().unwrap().read(output.offset(), 8).unwrap(), 0);

        drop(attachment2);
        drop(peer2);
        drop(attachment1);
        drop(peer1);
        drop(reused);
    }

    /// A release whose payload scrub fails must not hand the dirty slot to the
    /// next configuration.
    #[test]
    fn a_failed_payload_scrub_keeps_the_slot_parked() {
        const LINK_ID: u32 = 0x51ef;
        let registry = registry();
        let peer0 = registry.reserve(LINK_ID, 0).unwrap();
        let peer1 = registry.reserve(LINK_ID, 1).unwrap();
        let link = Arc::clone(peer0.link());
        let peer0_id = peer0.peer_id();
        let epoch_offset = link
            .layout()
            .peer_epoch_offset(peer0_id, link.max_peers())
            .unwrap();
        let output = link.layout().outputs()[usize::from(peer0_id.value())];
        let initial_epoch = link
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        let stale_payload = 0xdead_beef_dead_beef;
        link.publish_state(peer0_id, 0x1111).unwrap();
        link.backing()
            .unwrap()
            .write(output.offset(), 8, stale_payload)
            .unwrap();

        link.release_slot_with_clear(peer0_id, |_backing, _output| {
            Err(IvshmemError::SharedMemoryOutOfRange {
                offset: 0,
                width: 8,
                size: 0,
            })
        });

        // The slot stays parked: no configuration may take it, its epoch was
        // never published, and its payload still belongs to the ended
        // reservation.
        assert_eq!(
            registry.reserve(LINK_ID, 0).unwrap_err(),
            IvshmemError::PeerAlreadyReserved {
                link: LINK_ID,
                peer: 0
            }
        );
        let backing = link.backing().unwrap();
        assert_eq!(backing.read(output.offset(), 8).unwrap(), stale_payload);
        assert_eq!(
            backing.read_u64_acquire(epoch_offset).unwrap(),
            initial_epoch
        );
        let state = link.state.lock_irqsave();
        assert!(matches!(
            slot_of(&state, peer0_id),
            Some(PeerSlot::Releasing)
        ));
        drop(state);

        drop(peer0);
        drop(peer1);
    }

    #[test]
    fn an_idle_link_is_pruned_from_the_registry() {
        let provider = Arc::new(TestMemoryProvider::default());
        let registry = IvshmemLinkRegistry::new(provider.clone());

        let first = registry.reserve(1, 0).unwrap();
        let first_backing = first.link().backing().unwrap();
        assert_eq!(registry.registered_links(), 1);
        drop(first);
        // The whole lifecycle ended, so the registry entry is gone and the next
        // reservation allocates fresh frames.
        assert_eq!(registry.registered_links(), 0);
        assert_eq!(first_backing.read(0, 4).unwrap(), 0);

        // A handle that outlives its reservation keeps the entry, so the next
        // reservation continues in the same link and reuses its backing.
        let retained = registry.reserve(1, 0).unwrap();
        let retained_link = Arc::clone(retained.link());
        let retained_backing = retained.link().backing().unwrap();
        assert!(!Arc::ptr_eq(&first_backing, &retained_backing));
        drop(retained);
        assert_eq!(registry.registered_links(), 1);

        let resumed = registry.reserve(1, 0).unwrap();
        assert!(Arc::ptr_eq(resumed.link(), &retained_link));
        // The link object survives, but each lifecycle owns a freshly zeroed
        // backing of its own.
        assert!(!Arc::ptr_eq(
            &resumed.link().backing().unwrap(),
            &retained_backing
        ));
        drop(resumed);
        assert_eq!(registry.registered_links(), 1);
        let retained_link_id = retained_link.id();
        drop(retained_link);
        assert_eq!(registry.registered_links(), 1);

        // The retained entry is still reusable, and releasing that reuse prunes
        // it because nothing else owns the link any more.
        let last = registry.reserve(1, 0).unwrap();
        assert_eq!(last.link().id(), retained_link_id);
        drop(last);
        assert_eq!(registry.registered_links(), 0);
        // Every activation allocated the exact section extent of the profile.
        let expected = LinkProfile::baseline().sections_size();
        assert!(
            provider
                .allocated_sizes()
                .iter()
                .all(|size| *size == expected)
        );
        assert!(!provider.allocated_sizes().is_empty());
    }

    #[test]
    fn reservation_drop_while_attached_stays_consistent() {
        let registry = registry();
        let reservation = registry.reserve(1, 0).unwrap();
        let peer = reservation.peer_id();
        let max_peers = reservation.link().max_peers();
        let state_offset = reservation
            .link()
            .layout()
            .state_entry_offset(peer, max_peers)
            .unwrap();
        let epoch_offset = reservation
            .link()
            .layout()
            .peer_epoch_offset(peer, max_peers)
            .unwrap();
        let output = reservation.link().layout().outputs()[usize::from(peer.value())];
        let backing = reservation.link().backing().unwrap();
        reservation.link().publish_state(peer, 0x1111).unwrap();
        backing.write(output.offset(), 8, 0xfeed_face).unwrap();
        let epoch = backing.read_u64_acquire(epoch_offset).unwrap();
        let attachment = reservation.attach().unwrap();

        drop(reservation);

        // The live attachment inherits the reservation's ownership: the slot
        // stays attached, so its state entry and private payload survive and no
        // new configuration identity may take the same peer id while the
        // endpoint is still running.
        assert!(attachment.is_current());
        assert_eq!(
            registry.reserve(1, 0).unwrap_err(),
            IvshmemError::PeerAlreadyReserved { link: 1, peer: 0 }
        );
        assert_eq!(backing.read(state_offset, 4).unwrap(), 0x1111);
        assert_eq!(backing.read(output.offset(), 8).unwrap(), 0xfeed_face);
        assert_eq!(
            backing.read_u64_acquire(epoch_offset).unwrap(),
            epoch,
            "a reservation drop must not release the attached slot"
        );
        // The endpoint still owns a usable attachment generation.
        attachment.reset().unwrap();
        assert_eq!(backing.read(state_offset, 4).unwrap(), 0);

        drop(attachment);

        // The last holder released the slot: only now does the link go idle, and
        // a restarted configuration may reuse the identity in a fresh lifecycle.
        assert_eq!(registry.registered_links(), 0);
        let recreated = registry.reserve(1, 0).unwrap();
        let recreated_attachment = recreated.attach().unwrap();
        // The restarted configuration runs in a fresh lifecycle: its own zeroed
        // backing, not the ended one.
        let recreated_backing = recreated.link().backing().unwrap();
        assert!(!Arc::ptr_eq(&backing, &recreated_backing));
        assert_eq!(recreated_backing.read(state_offset, 4).unwrap(), 0);
        drop(recreated_attachment);
    }

    #[test]
    fn many_links_can_coexist_in_one_registry() {
        let registry = registry();
        let mut links = Vec::new();
        for link_id in 0..8u32 {
            links.push(registry.reserve(link_id, 0).unwrap());
        }
        for (index, link) in links.iter().enumerate() {
            assert_eq!(link.link().id().value(), index as u32);
        }
    }

    #[test]
    fn routes_a_doorbell_to_the_target_and_not_to_others() {
        let (peer0, peer1) = attached_pair();
        let sink0 = EventRecorder::new();
        let sink1 = EventRecorder::new();
        let attachment0 = peer0.attach().unwrap();
        let attachment1 = peer1.attach().unwrap();
        attachment0.set_event_sink(sink0.clone()).unwrap();
        attachment1.set_event_sink(sink1.clone()).unwrap();

        let written = doorbell(1, 0);
        attachment0
            .link()
            .deliver_doorbell(attachment0.peer_id(), written);
        assert_eq!(
            sink1.events(),
            vec![DoorbellEvent::new(attachment0.peer_id(), written)]
        );
        assert!(sink0.events().is_empty());
    }

    #[test]
    fn repeated_doorbells_merge_into_one_pending_bit() {
        let (peer0, peer1) = attached_pair();
        let sink1 = Arc::new(RegisterSink(Mutex::new(IvshmemRegisters::new())));
        let attachment0 = peer0.attach().unwrap();
        let attachment1 = peer1.attach().unwrap();
        attachment1.set_event_sink(sink1.clone()).unwrap();

        let link = attachment0.link();
        link.deliver_doorbell(attachment0.peer_id(), doorbell(1, 0));
        link.deliver_doorbell(attachment0.peer_id(), doorbell(1, 0));
        assert_eq!(sink1.pending(), 1);

        // The guest clears via W1C and the next doorbell pends again.
        sink1
            .0
            .lock()
            .unwrap()
            .write(crate::ivshmem::EVENT_STATUS_OFFSET, 1)
            .unwrap();
        assert_eq!(sink1.pending(), 0);
        link.deliver_doorbell(attachment0.peer_id(), doorbell(1, 0));
        assert_eq!(sink1.pending(), 1);
    }

    #[test]
    fn inactive_targets_and_unsupported_vectors_are_ignored() {
        // Peer 0 stays reserved without attaching: it is the inactive target.
        let (_peer0, peer1) = attached_pair();
        let sink1 = EventRecorder::new();
        let attachment1 = peer1.attach().unwrap();
        attachment1.set_event_sink(sink1.clone()).unwrap();

        // Peer 0 is reserved but not attached: the doorbell is a no-op.
        attachment1
            .link()
            .deliver_doorbell(attachment1.peer_id(), doorbell(0, 0));
        // Vector 1 is not supported by the current profile: also a no-op.
        attachment1
            .link()
            .deliver_doorbell(attachment1.peer_id(), doorbell(1, 1));
        // An out-of-profile target is a no-op, not a device error.
        attachment1
            .link()
            .deliver_doorbell(attachment1.peer_id(), doorbell(9, 0));
        assert!(sink1.events().is_empty());
    }

    #[test]
    fn a_failing_sink_is_ignored_without_panicking() {
        let (peer0, _peer1) = attached_pair();
        let attachment0 = peer0.attach().unwrap();
        attachment0.set_event_sink(Arc::new(FailingSink)).unwrap();
        attachment0
            .link()
            .deliver_doorbell(attachment0.peer_id(), doorbell(0, 0));
    }

    #[test]
    fn a_detached_endpoint_stops_receiving_doorbells() {
        let (peer0, peer1) = attached_pair();
        let sink1 = EventRecorder::new();
        let attachment0 = peer0.attach().unwrap();
        let attachment1 = peer1.attach().unwrap();
        attachment1.set_event_sink(sink1.clone()).unwrap();
        drop(attachment1);

        attachment0
            .link()
            .deliver_doorbell(attachment0.peer_id(), doorbell(1, 0));
        assert!(sink1.events().is_empty());
    }

    #[test]
    fn a_stale_sink_does_not_survive_reattachment() {
        let registry = registry();
        let reservation = registry.reserve(1, 0).unwrap();
        let stale = reservation.attach().unwrap();
        let stale_sink = EventRecorder::new();
        stale.set_event_sink(stale_sink.clone()).unwrap();
        drop(stale);
        // Bundle retries attach a new generation and must start without the
        // previous attachment's sink.
        let fresh = reservation.attach().unwrap();
        fresh
            .link()
            .deliver_doorbell(PeerId::new(1), doorbell(0, 0));
        assert!(stale_sink.events().is_empty());
    }

    #[test]
    fn set_event_sink_requires_the_current_attachment_generation() {
        let registry = registry();
        let reservation = registry.reserve(1, 0).unwrap();
        let current = reservation.attach().unwrap();
        // A stale-generation handle cannot arise in safe code: attachments
        // are neither Clone nor re-attachable while held. This white-box
        // handle exercises the generation guard on purpose.
        let stale = PeerAttachment {
            reservation: Arc::clone(&reservation.inner),
            generation: current.generation.wrapping_sub(1),
        };
        let epoch_offset = reservation
            .link()
            .layout()
            .peer_epoch_offset(reservation.peer_id(), reservation.link().max_peers())
            .unwrap();
        let epoch = reservation
            .link()
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        assert_eq!(
            stale.set_event_sink(EventRecorder::new()),
            Err(IvshmemError::PeerNotReserved { link: 1, peer: 0 })
        );
        assert_eq!(
            stale.reset(),
            Err(IvshmemError::PeerNotReserved { link: 1, peer: 0 })
        );
        assert_eq!(
            reservation
                .link()
                .backing()
                .unwrap()
                .read_u64_acquire(epoch_offset)
                .unwrap(),
            epoch
        );
        current.set_event_sink(EventRecorder::new()).unwrap();
    }

    #[test]
    fn sinks_run_outside_the_peer_table_lock() {
        let registry = registry();
        let reservation = registry.reserve(1, 0).unwrap();
        let link = Arc::clone(reservation.link());
        let attachment = reservation.attach().unwrap();
        let probe = Arc::new(LockProbeSink {
            link: Arc::clone(&link),
            lock_observed: AtomicBool::new(false),
        });
        attachment.set_event_sink(probe.clone()).unwrap();
        link.deliver_doorbell(PeerId::new(1), doorbell(0, 0));
        assert!(!probe.lock_observed.load(Ordering::Relaxed));
    }

    #[test]
    fn reset_publishes_epoch_then_notifies_survivors_without_locks() {
        let (peer0, peer1) = attached_pair();
        let attachment0 = peer0.attach().unwrap();
        let attachment1 = peer1.attach().unwrap();
        let sink0 = EventRecorder::new();
        let sink1 = EventRecorder::new();
        attachment0.set_event_sink(sink0.clone()).unwrap();
        attachment1.set_event_sink(sink1.clone()).unwrap();
        let link = Arc::clone(attachment0.link());
        let epoch_offset = link
            .layout()
            .peer_epoch_offset(attachment0.peer_id(), link.max_peers())
            .unwrap();
        let initial_epoch = link
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        assert_ne!(initial_epoch, 0);
        let stale_payload = 0x1122_3344_5566_7788;
        link.backing()
            .unwrap()
            .write(0x1000, 8, stale_payload)
            .unwrap();

        attachment0.reset().unwrap();

        let current_epoch = link
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        assert_eq!(current_epoch, initial_epoch + 1);
        assert_eq!(
            link.backing().unwrap().read(0x1000, 8).unwrap(),
            stale_payload
        );
        assert_eq!(sink1.epochs(), vec![(attachment0.peer_id(), current_epoch)]);
        assert!(sink0.epochs().is_empty());
        assert_eq!(
            link.backing()
                .unwrap()
                .read(
                    link.layout()
                        .state_entry_offset(attachment0.peer_id(), link.max_peers())
                        .unwrap(),
                    4,
                )
                .unwrap(),
            0
        );
        assert!(!link.state.is_locked());
    }

    #[test]
    fn lifecycle_notifications_run_outside_the_peer_table_lock() {
        let (peer0, peer1) = attached_pair();
        let attachment0 = peer0.attach().unwrap();
        let attachment1 = peer1.attach().unwrap();
        let link = Arc::clone(attachment1.link());
        let offset = link
            .layout()
            .peer_epoch_offset(attachment0.peer_id(), link.max_peers())
            .unwrap();
        let probe = Arc::new(EpochPublishProbe {
            link: Arc::clone(&link),
            offset,
            published: AtomicBool::new(false),
            lock_observed: AtomicBool::new(false),
        });
        attachment1.set_event_sink(probe.clone()).unwrap();

        attachment0.reset().unwrap();

        assert!(probe.published.load(Ordering::Relaxed));
        assert!(!probe.lock_observed.load(Ordering::Relaxed));
    }

    #[test]
    fn detach_and_release_publish_epochs_to_remaining_sinks() {
        let (peer0, peer1) = attached_pair();
        let attachment0 = peer0.attach().unwrap();
        let attachment1 = peer1.attach().unwrap();
        let sink0 = EventRecorder::new();
        let sink1 = EventRecorder::new();
        attachment0.set_event_sink(sink0.clone()).unwrap();
        attachment1.set_event_sink(sink1.clone()).unwrap();
        let link = Arc::clone(attachment0.link());
        let peer1_id = attachment1.peer_id();
        let offset = link
            .layout()
            .peer_epoch_offset(peer1_id, link.max_peers())
            .unwrap();
        let initial = link.backing().unwrap().read_u64_acquire(offset).unwrap();
        link.publish_state(peer1_id, 0x55).unwrap();

        drop(attachment1);
        let after_detach = link.backing().unwrap().read_u64_acquire(offset).unwrap();
        assert_eq!(after_detach, initial + 1);
        assert_eq!(sink0.epochs(), vec![(peer1_id, after_detach)]);
        assert!(sink1.epochs().is_empty());
        assert_eq!(
            link.backing()
                .unwrap()
                .read(
                    link.layout()
                        .state_entry_offset(peer1_id, link.max_peers())
                        .unwrap(),
                    4,
                )
                .unwrap(),
            0
        );

        let registry = registry();
        let peer2 = registry.reserve(1, 0).unwrap();
        let peer3 = registry.reserve(1, 1).unwrap();
        let attachment2 = peer2.attach().unwrap();
        let attachment3 = peer3.attach().unwrap();
        let sink2 = EventRecorder::new();
        let sink3 = EventRecorder::new();
        attachment2.set_event_sink(sink2.clone()).unwrap();
        attachment3.set_event_sink(sink3.clone()).unwrap();
        let link = Arc::clone(attachment2.link());
        let offset = link
            .layout()
            .peer_epoch_offset(attachment3.peer_id(), link.max_peers())
            .unwrap();
        let initial = link.backing().unwrap().read_u64_acquire(offset).unwrap();
        let peer3_id = attachment3.peer_id();
        link.publish_state(peer3_id, 0x66).unwrap();

        // The reservation drop alone releases nothing while its endpoint is
        // still attached: the attachment owns the reservation.
        drop(peer3);
        assert_eq!(
            link.backing().unwrap().read_u64_acquire(offset).unwrap(),
            initial
        );
        assert!(sink2.epochs().is_empty());

        // Detaching ends the endpoint generation and the last owner then
        // releases the slot, so both publish to the surviving peer.
        drop(attachment3);
        let after_release = link.backing().unwrap().read_u64_acquire(offset).unwrap();
        assert_eq!(after_release, initial + 2);
        assert_eq!(
            sink2.epochs(),
            vec![(peer3_id, initial + 1), (peer3_id, after_release)]
        );
        assert!(sink3.epochs().is_empty());
        assert_eq!(
            link.backing()
                .unwrap()
                .read(
                    link.layout()
                        .state_entry_offset(peer3_id, link.max_peers())
                        .unwrap(),
                    4,
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn state_writes_publish_into_the_shared_state_table() {
        let (peer0, peer1) = attached_pair();
        let link0 = Arc::clone(peer0.link());
        let link1 = Arc::clone(peer1.link());

        link0.publish_state(PeerId::new(0), 0x0001_0002).unwrap();
        // The owning link sees the entry through its own backing, and the
        // other peer's link is the same object: one shared state table.
        assert_eq!(link0.backing().unwrap().read(0, 4).unwrap(), 0x0001_0002);
        assert_eq!(link1.backing().unwrap().read(0, 4).unwrap(), 0x0001_0002);
        // The second peer's entry stays untouched.
        assert_eq!(link1.backing().unwrap().read(4, 4).unwrap(), 0);

        // Reserved bytes inside the state-table page read zero even after
        // entries are published.
        assert_eq!(link0.backing().unwrap().read(0x8, 4).unwrap(), 0);
        assert_eq!(link0.backing().unwrap().read(0xffc, 4).unwrap(), 0);

        // Clearing zeroes the entry without touching the shared region.
        link0.clear_state(PeerId::new(0)).unwrap();
        assert_eq!(link0.backing().unwrap().read(0, 4).unwrap(), 0);
    }

    #[test]
    fn state_publish_rejects_unknown_peers() {
        let registry = registry();
        let reservation = registry.reserve(1, 0).unwrap();
        let link = Arc::clone(reservation.link());
        assert_eq!(
            link.publish_state(PeerId::new(2), 0),
            Err(IvshmemError::PeerOutOfProfile {
                peer: 2,
                max_peers: MAX_PEERS
            })
        );
    }

    #[test]
    fn link_profile_rejects_invalid_configurations() {
        assert!(LinkProfile::new(0, 0, 0x1000).is_err());
        assert!(LinkProfile::new(65, 0, 0x1000).is_err());
        assert!(LinkProfile::new(2, 0x800, 0x1000).is_err());
        assert!(LinkProfile::new(2, 0, 0).is_err());
        assert!(LinkProfile::new(2, 0, 0x800).is_err());
        // The baseline is a valid profile.
        assert_eq!(LinkProfile::baseline().max_peers(), 2);
        assert_eq!(LinkProfile::baseline().common_size(), 0);
        assert_eq!(LinkProfile::baseline().bar2_size(), SHARED_MEMORY_SIZE);
        assert_eq!(
            LinkProfile::baseline().bar2_cache_policy(),
            Bar2CachePolicy::NonCacheable
        );
        assert!(!LinkProfile::baseline().message_lanes());

        let write_back = LinkProfile::baseline()
            .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
            .unwrap();
        assert_eq!(write_back.bar2_cache_policy(), Bar2CachePolicy::WriteBack);
        // Write-back is no longer tied to the two-peer profile; only a shared
        // common section keeps it out, because several writers would alias the
        // same cache lines there.
        let three_peer_write_back = LinkProfile::new(3, 0, 0x1000)
            .unwrap()
            .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
            .unwrap();
        assert_eq!(
            three_peer_write_back.bar2_cache_policy(),
            Bar2CachePolicy::WriteBack
        );
        assert!(
            LinkProfile::new(2, 0x1000, 0x1000)
                .unwrap()
                .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
                .is_err()
        );
    }

    #[test]
    fn message_lane_profile_binds_peer_geometry_and_cache_policy() {
        let inherited_non_cacheable = LinkProfile::new(3, 0, 0x6000)
            .unwrap()
            .with_message_lanes()
            .unwrap();
        assert!(inherited_non_cacheable.message_lanes());
        assert_eq!(
            inherited_non_cacheable.bar2_cache_policy(),
            Bar2CachePolicy::NonCacheable
        );

        let profile = LinkProfile::new_message_lanes(3, 0, 0x6000).unwrap();
        assert!(profile.message_lanes());
        assert_eq!(profile.bar2_cache_policy(), Bar2CachePolicy::WriteBack);
        assert_eq!(profile.with_message_lanes().unwrap(), profile);
        let benchmark_non_cacheable = profile
            .with_bar2_cache_policy(Bar2CachePolicy::NonCacheable)
            .unwrap();
        assert_eq!(
            benchmark_non_cacheable.bar2_cache_policy(),
            Bar2CachePolicy::NonCacheable
        );

        let maximum =
            LinkProfile::new_message_lanes(MESSAGE_LANES_MAX_PEERS, 0, 99 * 0x3000).unwrap();
        assert!(maximum.message_lanes());
        assert_eq!(maximum.max_peers(), 100);
        assert_eq!(maximum.bar2_cache_policy(), Bar2CachePolicy::WriteBack);

        assert!(
            LinkProfile::new(2, 0, 0x7000)
                .unwrap()
                .with_message_lanes()
                .is_err()
        );
        assert!(
            LinkProfile::new(3, 0x1000, 0x7000)
                .unwrap()
                .with_message_lanes()
                .is_err()
        );
        // Two remote lanes of 0x2800 each round down to one 8 KiB stride per
        // lane, which is exactly the version-2 zero-hole channel size.
        let dense = LinkProfile::new(3, 0, 0x5000)
            .unwrap()
            .with_message_lanes()
            .unwrap();
        assert!(dense.message_lanes());
        assert!(
            LinkProfile::new(3, 0, 0x3000)
                .unwrap()
                .with_message_lanes()
                .is_err()
        );
        assert!(
            LinkProfile::baseline()
                .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
                .unwrap()
                .with_message_lanes()
                .is_err()
        );
        assert_eq!(
            LinkProfile::new_message_lanes(3, 0, 0x6000)
                .unwrap()
                .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
                .unwrap(),
            profile
        );
    }

    #[test]
    fn message_lane_bar2_has_checked_empty_and_payload_minima() {
        const REMOTE_PEERS: u64 = 99;
        const EMPTY_LANE: u64 = 8 * 1024;
        const PAYLOAD_LANE: u64 = 16 * 1024;

        let empty =
            LinkProfile::new_message_lanes(MESSAGE_LANES_MAX_PEERS, 0, REMOTE_PEERS * EMPTY_LANE)
                .unwrap();
        assert_eq!(empty.bar2_size(), 0x0800_0000);
        assert!(LinkProfile::new(MESSAGE_LANES_MAX_PEERS, 0, REMOTE_PEERS * EMPTY_LANE).is_err());

        let with_payload =
            LinkProfile::new_message_lanes(MESSAGE_LANES_MAX_PEERS, 0, REMOTE_PEERS * PAYLOAD_LANE)
                .unwrap();
        assert_eq!(with_payload.bar2_size(), MESSAGE_LANES_MAX_BAR2_SIZE);
        assert!(LinkProfile::new_message_lanes(MESSAGE_LANES_MAX_PEERS, 0, 0x29_0000).is_err());
        // The allocation is the exact section extent, not the power-of-two BAR.
        assert_eq!(
            empty.sections_size(),
            0x1000 + 100 * REMOTE_PEERS * EMPTY_LANE
        );
        assert_eq!(
            with_payload.sections_size(),
            0x1000 + 100 * REMOTE_PEERS * PAYLOAD_LANE
        );
        assert!(empty.sections_size() < empty.bar2_size());
        assert!(
            LinkProfile::new_message_lanes(
                MESSAGE_LANES_MAX_PEERS + 1,
                0,
                REMOTE_PEERS * EMPTY_LANE
            )
            .is_err()
        );
    }

    #[test]
    fn profile_derives_the_bounded_32_mib_layout_and_rejects_oversize_or_overflow() {
        assert_eq!(
            LinkProfile::new(1, 0, 0x1000).unwrap().bar2_size(),
            SHARED_MEMORY_SIZE
        );
        assert_eq!(
            LinkProfile::new(3, 0, 0x5000).unwrap().bar2_size(),
            SHARED_MEMORY_SIZE
        );
        let row_fixture = LinkProfile::new(2, 0, 0x00c0_0000).unwrap();
        assert_eq!(row_fixture.bar2_size(), MAX_RAW_BAR2_SIZE);
        assert_eq!(
            LinkProfile::new(2, 0, 0x00ff_f000).unwrap().bar2_size(),
            MAX_RAW_BAR2_SIZE
        );

        let provider = Arc::new(TestMemoryProvider::default());
        let registry = IvshmemLinkRegistry::new(provider.clone());
        assert_eq!(
            registry
                .reserve_with_profile(1, 2, row_fixture)
                .unwrap_err(),
            IvshmemError::PeerOutOfProfile {
                peer: 2,
                max_peers: 2
            }
        );
        assert!(LinkProfile::new(2, 0, 0x0100_0000).is_err());
        assert!(LinkProfile::new(2, u64::MAX - 0xfff, 0x1000).is_err());
        assert!(LinkProfile::new(2, 0, u64::MAX - 0xfff).is_err());
        assert!(provider.allocated_sizes().is_empty());
    }

    #[test]
    fn a_candidate_that_never_becomes_visible_returns_its_backing() {
        let provider = Arc::new(TestMemoryProvider::default());
        let table = Arc::new(LinkTable {
            links: RawSpinLock::new(BTreeMap::new()),
        });
        let provider_for_link: Arc<dyn SharedMemoryProvider> = provider.clone();
        let candidate = IvshmemLink::new(
            LinkId::new(7),
            LinkProfile::baseline(),
            provider_for_link,
            &table,
        )
        .unwrap();
        candidate.reserve_peer(PeerId::new(0)).unwrap();
        assert_eq!(provider.live_allocations(), 1);

        // A candidate that lost the registry race is dropped without ever being
        // visible, so the frames it acquired are never published to a peer and
        // go back to the provider instead of being kept behind.
        candidate.retire_unpublished_backing();
        assert_eq!(provider.live_allocations(), 0);
    }

    #[test]
    fn failed_first_allocation_does_not_publish_the_requested_profile() {
        let provider = Arc::new(TestMemoryProvider::default());
        let registry = IvshmemLinkRegistry::new(provider.clone());
        provider.fail_next_allocation();

        assert!(matches!(
            registry.reserve_with_profile(1, 0, LinkProfile::new(1, 0, 0x1000).unwrap()),
            Err(IvshmemError::AllocationFailed { .. })
        ));

        let reservation = registry
            .reserve_with_profile(1, 0, LinkProfile::new(1, 0, 0x2000).unwrap())
            .unwrap();
        assert_eq!(reservation.link().profile().output_size(), 0x2000);
        // The backing covers the state page plus the single output section.
        assert_eq!(provider.allocated_sizes(), vec![0x3000]);
    }

    #[test]
    fn creation_and_reactivation_allocate_the_same_profile_size() {
        let provider = Arc::new(TestMemoryProvider::default());
        let registry = IvshmemLinkRegistry::new(provider.clone());
        let profile = LinkProfile::new(2, 0, 0x7000).unwrap();

        let first = registry.reserve_with_profile(1, 0, profile).unwrap();
        assert_eq!(first.link().bar2_size(), profile.bar2_size());
        assert_eq!(first.link().layout().bar2_size(), profile.bar2_size());
        drop(first);

        let second = registry.reserve_with_profile(1, 0, profile).unwrap();
        assert_eq!(second.link().bar2_size(), profile.bar2_size());
        assert_eq!(second.link().layout().bar2_size(), profile.bar2_size());
        assert_eq!(
            provider.allocated_sizes(),
            vec![profile.sections_size(), profile.sections_size()]
        );
        assert_eq!(profile.sections_size(), 0x1000 + 2 * 0x7000);
        assert!(profile.sections_size() < profile.bar2_size());
    }

    #[test]
    fn reservations_must_declare_matching_profiles() {
        let registry = registry();
        let _peer0 = registry
            .reserve_with_profile(1, 0, LinkProfile::new(3, 0x1000, 0x2000).unwrap())
            .unwrap();
        // A different profile for the same link mismatches.
        let error = registry
            .reserve_with_profile(1, 1, LinkProfile::baseline())
            .unwrap_err();
        assert!(matches!(
            error,
            IvshmemError::LinkProfileMismatch { link: 1, .. }
        ));
        // The matching profile reserves normally.
        registry
            .reserve_with_profile(1, 1, LinkProfile::new(3, 0x1000, 0x2000).unwrap())
            .unwrap();

        let write_back = LinkProfile::baseline()
            .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
            .unwrap();
        let _wb_peer0 = registry.reserve_with_profile(2, 0, write_back).unwrap();
        let error = registry
            .reserve_with_profile(2, 1, LinkProfile::baseline())
            .unwrap_err();
        assert!(matches!(
            error,
            IvshmemError::LinkProfileMismatch { link: 2, .. }
        ));
        registry.reserve_with_profile(2, 1, write_back).unwrap();

        let message_lanes = LinkProfile::new_message_lanes(3, 0, 0x6000).unwrap();
        assert_eq!(
            message_lanes.bar2_cache_policy(),
            Bar2CachePolicy::WriteBack
        );
        let _message_peer0 = registry.reserve_with_profile(3, 0, message_lanes).unwrap();
        let error = registry
            .reserve_with_profile(
                3,
                1,
                message_lanes
                    .with_bar2_cache_policy(Bar2CachePolicy::NonCacheable)
                    .unwrap(),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            IvshmemError::LinkProfileMismatch { link: 3, .. }
        ));
        let error = registry
            .reserve_with_profile(3, 1, LinkProfile::new(3, 0, 0x6000).unwrap())
            .unwrap_err();
        assert!(matches!(
            error,
            IvshmemError::LinkProfileMismatch { link: 3, .. }
        ));
        registry.reserve_with_profile(3, 1, message_lanes).unwrap();
    }

    #[test]
    fn generation_advances_when_the_lifecycle_ends() {
        let registry = registry();
        let reservation = registry
            .reserve_with_profile(1, 0, LinkProfile::baseline())
            .unwrap();
        let link = Arc::clone(reservation.link());
        assert_eq!(link.generation().value(), 0);
        let epoch_offset = link
            .layout()
            .peer_epoch_offset(reservation.peer_id(), link.max_peers())
            .unwrap();
        let initial_epoch = link
            .backing()
            .unwrap()
            .read_u64_acquire(epoch_offset)
            .unwrap();
        assert_ne!(initial_epoch, 0);
        drop(reservation);
        // The skeleton survives with an advanced generation.
        assert_eq!(link.generation().value(), 1);
        // Re-reserving lands in the fresh lifecycle.
        let reattached = registry
            .reserve_with_profile(1, 0, LinkProfile::baseline())
            .unwrap();
        assert_eq!(reattached.link().generation().value(), 1);
        // The rebuilt backing is zeroed: old state is structurally invalid.
        assert_eq!(reattached.link().backing().unwrap().read(0, 4).unwrap(), 0);
        // The host-owned epoch survives the zeroed backing and reactivation.
        assert!(
            reattached
                .link()
                .backing()
                .unwrap()
                .read_u64_acquire(epoch_offset)
                .unwrap()
                > initial_epoch
        );
    }

    #[test]
    fn three_peers_route_without_cross_talk() {
        let registry = registry();
        let profile = LinkProfile::new(3, 0, 0x2000).unwrap();
        let reservations = [
            registry.reserve_with_profile(1, 0, profile).unwrap(),
            registry.reserve_with_profile(1, 1, profile).unwrap(),
            registry.reserve_with_profile(1, 2, profile).unwrap(),
        ];
        let sinks = [
            EventRecorder::new(),
            EventRecorder::new(),
            EventRecorder::new(),
        ];
        let attachments = [
            reservations[0].attach().unwrap(),
            reservations[1].attach().unwrap(),
            reservations[2].attach().unwrap(),
        ];
        for (attachment, sink) in attachments.iter().zip(sinks.iter()) {
            attachment.set_event_sink(sink.clone()).unwrap();
        }

        // Peer 1 rings peer 2 only.
        attachments[1]
            .link()
            .deliver_doorbell(attachments[1].peer_id(), doorbell(2, 0));
        assert_eq!(sinks[2].events().len(), 1);
        assert!(sinks[0].events().is_empty());
        assert!(sinks[1].events().is_empty());

        // Peer 0 rings peer 0 (self) only.
        attachments[0]
            .link()
            .deliver_doorbell(attachments[0].peer_id(), doorbell(0, 0));
        assert_eq!(sinks[0].events().len(), 1);
        assert_eq!(sinks[2].events().len(), 1);
    }

    #[test]
    fn doorbell_diagnostics_log_once_per_interval() {
        let counter = AtomicU32::new(0);
        assert!(IgnoredDoorbellCounters::should_log(&counter));
        // Occurrences 2..1023 stay silent; 1024 logs again.
        for _ in 1..DOORBELL_DIAGNOSTIC_INTERVAL - 1 {
            assert!(!IgnoredDoorbellCounters::should_log(&counter));
        }
        assert!(IgnoredDoorbellCounters::should_log(&counter));
    }
}
