//! Message V1 transport over owner-only ivshmem output regions.
//!
//! Each peer owns one writable output region and maps the peer's corresponding
//! region read-only. A region contains the local TX tail and slots plus the
//! local RX head/credit for traffic produced by the peer. This split keeps
//! every writable cursor in the writer's own region; neither peer constructs a
//! writable view of the other peer's section.
//!
//! One [`IvshmemMessagePort`] represents one per-peer lane. Device discovery,
//! BAR mapping, doorbells, and State transitions remain outside this crate.
//!
//! The first 256 bytes of every output region contain `u32` atomics at these
//! byte offsets: magic 0, version 4, header size 8, channel size 12, slot size
//! 16, slot count 20, incarnation 24, peer incarnation 28, session state 32,
//! TX tail 36, RX head 40, optional feature bitmap 44, the bitmap-owning
//! incarnation 48, and the publishing epoch at 52 (low word) and 56 (high
//! word). Direct-payload descriptors optionally use bytes 64..76. Message V1
//! slots begin at byte 256. Each slot is 256-byte aligned and the channel holds
//! [`IVSHMEM_RING_CAPACITY`] of them, so the channel occupies
//! [`IVSHMEM_MESSAGE_CHANNEL_SIZE`] (8192) bytes: exactly two 4 KiB pages with
//! no internal hole. Payload bytes start at byte 8192. Control words use the
//! peers' common native byte order; Message V1 frame fields remain
//! little-endian.

mod backend;
mod channel;
mod error;
mod lanes;
mod payload;

use core::{
    mem::{align_of, offset_of, size_of},
    num::NonZeroU32,
};

pub(crate) use backend::{IvshmemSessionGuard, IvshmemSlotConsumer, IvshmemSlotProducer};
pub(crate) use channel::{IvshmemLocalChannel, IvshmemPeerChannel};
pub use error::{IvshmemMessageError, IvshmemRegionRole};
pub use lanes::{
    IVSHMEM_LANE_MAX_PEERS, IVSHMEM_LANE_PAYLOAD_OFFSET, IVSHMEM_PCI_FEATURE_MESSAGE_LANES,
    IvshmemLaneError, IvshmemLaneLayout,
};
pub use payload::{
    IvshmemPayloadError, IvshmemPayloadMetadata, IvshmemPayloadSession, IvshmemPayloadView,
    IvshmemPayloadWriter,
};

use crate::{
    IVSHMEM_MESSAGE_CHANNEL_SIZE, IVSHMEM_RING_CAPACITY, IVSHMEM_SLOT_SIZE, IvshmemEndpoints,
    ivshmem::channel::IvshmemHeader,
};

/// Wire header shape used only for compile-time offsets and size/alignment.
/// Mapped bytes are always accessed field-by-field through atomics.
#[repr(C, align(256))]
struct IvshmemMessageHeaderLayout {
    magic: u32,
    version: u32,
    header_size: u32,
    channel_size: u32,
    slot_size: u32,
    slot_count: u32,
    incarnation: u32,
    peer_incarnation: u32,
    session_state: u32,
    tx_tail: u32,
    rx_head: u32,
    features: u32,
    feature_incarnation: u32,
    local_epoch_lo: u32,
    local_epoch_hi: u32,
    _payload_reserved_60: u32,
    payload_offset: u32,
    payload_len: u32,
    payload_sequence: u32,
    payload_ack_sequence: u32,
    _payload_reserved_80_92: [u32; 4],
}

/// Magic identifying this ivshmem message-channel layout.
const IVSHMEM_MESSAGE_MAGIC: u32 = 0x4956_5348;
/// Version of the ivshmem message-channel layout and handshake.
const IVSHMEM_MESSAGE_VERSION: u32 = 2;
/// Wire value for an unpublished or invalid session.
const IVSHMEM_SESSION_INVALID: u32 = 0;
/// Wire value for a local incarnation waiting for a peer.
const IVSHMEM_SESSION_SEEKING: u32 = 1;
/// Wire value after recording a stable peer incarnation.
const IVSHMEM_SESSION_ACKNOWLEDGED: u32 = 2;
/// Required alignment of each owner output region passed to this module.
const IVSHMEM_MESSAGE_ALIGNMENT: usize = align_of::<IvshmemMessageHeaderLayout>();
/// Fixed header bytes at the start of each owner output region.
const IVSHMEM_CHANNEL_HEADER_SIZE: usize = size_of::<IvshmemMessageHeaderLayout>();

const _: () = {
    assert!(offset_of!(IvshmemMessageHeaderLayout, magic) == 0);
    assert!(offset_of!(IvshmemMessageHeaderLayout, version) == 4);
    assert!(offset_of!(IvshmemMessageHeaderLayout, header_size) == 8);
    assert!(offset_of!(IvshmemMessageHeaderLayout, channel_size) == 12);
    assert!(offset_of!(IvshmemMessageHeaderLayout, slot_size) == 16);
    assert!(offset_of!(IvshmemMessageHeaderLayout, slot_count) == 20);
    assert!(offset_of!(IvshmemMessageHeaderLayout, incarnation) == 24);
    assert!(offset_of!(IvshmemMessageHeaderLayout, peer_incarnation) == 28);
    assert!(offset_of!(IvshmemMessageHeaderLayout, session_state) == 32);
    assert!(offset_of!(IvshmemMessageHeaderLayout, tx_tail) == 36);
    assert!(offset_of!(IvshmemMessageHeaderLayout, rx_head) == 40);
    assert!(offset_of!(IvshmemMessageHeaderLayout, features) == 44);
    assert!(offset_of!(IvshmemMessageHeaderLayout, feature_incarnation) == 48);
    assert!(offset_of!(IvshmemMessageHeaderLayout, local_epoch_lo) == 52);
    assert!(offset_of!(IvshmemMessageHeaderLayout, local_epoch_hi) == 56);
    assert!(offset_of!(IvshmemMessageHeaderLayout, _payload_reserved_60) == 60);
    assert!(offset_of!(IvshmemMessageHeaderLayout, payload_offset) == 64);
    assert!(offset_of!(IvshmemMessageHeaderLayout, payload_len) == 68);
    assert!(offset_of!(IvshmemMessageHeaderLayout, payload_sequence) == 72);
    assert!(offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence) == 76);
    assert!(offset_of!(IvshmemMessageHeaderLayout, _payload_reserved_80_92) == 80);
    assert!(IVSHMEM_MESSAGE_ALIGNMENT == 256);
    assert!(IVSHMEM_CHANNEL_HEADER_SIZE == 256);
    assert!(
        IVSHMEM_MESSAGE_CHANNEL_SIZE
            == IVSHMEM_CHANNEL_HEADER_SIZE + IVSHMEM_RING_CAPACITY * IVSHMEM_SLOT_SIZE
    );
    assert!(IVSHMEM_MESSAGE_CHANNEL_SIZE == 2 * 4096);
};

/// Optional Message V1 capabilities that both peers can negotiate explicitly.
///
/// Unknown bits are ignored when wire bitmaps are read. The base Message V1
/// geometry is not a feature bit and always remains required.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IvshmemFeatures(u32);

impl IvshmemFeatures {
    /// No optional capabilities.
    pub const NONE: Self = Self(0);
    /// The direct-payload descriptor extension is enabled for this session.
    pub const PAYLOAD_DESCRIPTOR: Self = Self(1 << 0);

    const KNOWN_BITS: u32 = Self::PAYLOAD_DESCRIPTOR.0;

    /// Masks unknown optional bits and constructs a feature set.
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits & Self::KNOWN_BITS)
    }

    /// Returns the known optional bits in this set.
    pub const fn bits(self) -> u32 {
        self.0 & Self::KNOWN_BITS
    }

    /// Returns whether no known optional feature is selected.
    pub const fn is_empty(self) -> bool {
        self.bits() == 0
    }

    /// Returns whether every feature in `feature` is selected.
    pub const fn contains(self, feature: Self) -> bool {
        self.bits() & feature.bits() == feature.bits()
    }

    /// Returns the features selected by both sets.
    pub const fn intersection(self, other: Self) -> Self {
        Self::from_bits(self.bits() & other.bits())
    }

    /// Returns the union of both known feature sets.
    pub const fn union(self, other: Self) -> Self {
        Self::from_bits(self.bits() | other.bits())
    }
}

/// Feature sets observed for one ready Message V1 session generation.
///
/// The enabled set is the intersection of the local and peer requested sets.
/// This value is a snapshot rather than a session lease; callers must still
/// validate the live session around each payload operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemFeatureNegotiation {
    local_requested: IvshmemFeatures,
    peer_requested: IvshmemFeatures,
    enabled: IvshmemFeatures,
}

impl IvshmemFeatureNegotiation {
    const fn new(local_requested: IvshmemFeatures, peer_requested: IvshmemFeatures) -> Self {
        Self {
            local_requested,
            peer_requested,
            enabled: local_requested.intersection(peer_requested),
        }
    }

    /// Returns the known optional features requested by this side.
    pub const fn local_requested(self) -> IvshmemFeatures {
        self.local_requested
    }

    /// Returns the known optional features requested by the peer.
    pub const fn peer_requested(self) -> IvshmemFeatures {
        self.peer_requested
    }

    /// Returns the optional features enabled for both peers.
    pub const fn enabled(self) -> IvshmemFeatures {
        self.enabled
    }
}

/// Observable lifecycle of one ivshmem message port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IvshmemSessionState {
    /// [`IvshmemMessagePort::begin_session`] has not run for this port.
    NotStarted,
    /// No stable, compatible peer incarnation has been observed yet.
    WaitingForPeer {
        /// Local incarnation published by this port.
        local: NonZeroU32,
    },
    /// This side acknowledged the peer but the reciprocal acknowledgement is
    /// not yet visible.
    WaitingForPeerAcknowledgement {
        /// Local incarnation published by this port.
        local: NonZeroU32,
        /// Stable peer incarnation observed by this port.
        peer: NonZeroU32,
    },
    /// Both sides acknowledged the same incarnations.
    Ready {
        /// Local incarnation published by this port.
        local: NonZeroU32,
        /// Peer incarnation observed by this port.
        peer: NonZeroU32,
    },
    /// The local channel no longer carries the incarnation selected by this
    /// port.
    LocalChanged {
        /// Incarnation selected when this port began.
        expected: NonZeroU32,
        /// Incarnation currently stored in the local region.
        observed: Option<NonZeroU32>,
    },
    /// A peer changed or reset its incarnation after this port recorded one.
    PeerChanged {
        /// Local incarnation published by this port.
        local: NonZeroU32,
        /// Incarnation previously acknowledged in the local region.
        expected_peer: NonZeroU32,
        /// Incarnation currently visible in the peer region.
        observed_peer: Option<NonZeroU32>,
    },
    /// The peer still has the expected incarnation but no longer acknowledges
    /// this local incarnation.
    PeerAcknowledgementLost {
        /// Local incarnation published by this port.
        local: NonZeroU32,
        /// Peer incarnation previously acknowledged.
        peer: NonZeroU32,
    },
    /// The two regions no longer describe one consistent session.
    ///
    /// The reciprocal incarnation fields may still match, but the peer's
    /// published epoch changed after this port connected, or the shared ring
    /// cursors left the single-capacity window both sides maintain. Both cases
    /// mean the backing was rebuilt or corrupted outside this session, so the
    /// port must never report [`Self::Ready`] again; callers discard their
    /// endpoints and start a new session.
    SessionLost {
        /// Local incarnation published by this port.
        local: NonZeroU32,
        /// Peer incarnation previously acknowledged.
        peer: NonZeroU32,
    },
}

/// One side of a full-duplex Message V1 connection over two ivshmem outputs.
///
/// The local output must be writable and the peer output must be mapped
/// read-only. The pair is not cloneable. Construct one port per peer lane and
/// use [`Self::try_connect`] once both peers are ready. At close, drop every
/// local endpoint derived from this port and then drop the port: `Drop`
/// invalidates a session the port still owns, and
/// [`Self::invalidate_session`] remains the explicit form when the caller needs
/// to observe the transition itself. Peer endpoints do not need to quiesce:
/// their owner-only atomic reads observe the invalid header and reject the old
/// generation. A later port over the persisted backing advances the preserved
/// local incarnation in [`Self::begin_session`], which is how a lane that ended
/// its session - explicitly, by timeout, or by dropping the session handle -
/// starts the next one; the peer learns from the new incarnation that it must
/// reopen its own session. A port that issued endpoints never acknowledges a
/// different incarnation.
pub struct IvshmemMessagePort<'a> {
    local: IvshmemLocalChannel<'a>,
    peer: IvshmemPeerChannel<'a>,
    local_output_len: usize,
    peer_output_len: usize,
    requested_features: IvshmemFeatures,
    local_incarnation: Option<NonZeroU32>,
    local_epoch: u64,
    peer_epoch: Option<u64>,
    connected: bool,
}

impl<'a> IvshmemMessagePort<'a> {
    /// Attaches one local writable output region and one peer read-only region.
    ///
    /// This entry point requests no optional capabilities. Use
    /// [`Self::attach_with_features`] when a device adapter explicitly enables
    /// an extension.
    ///
    /// The base transport interprets only the first 8192 bytes, the zero-hole
    /// two-page channel. When the payload-descriptor feature is negotiated,
    /// bytes from 8192 through the end of both attached ranges form the bounded
    /// direct-payload window. Other bytes remain outside this protocol.
    ///
    /// # Safety
    ///
    /// The caller must guarantee all of the following:
    ///
    /// - `local_output..local_output + local_output_len` is a valid, writable
    ///   Normal shared-memory mapping for `'a` that supports 32-bit atomic
    ///   loads and stores, and the caller has exclusive protocol ownership of
    ///   that output section.
    /// - `peer_output..peer_output + peer_output_len` is a valid read-only
    ///   Normal shared-memory mapping of the peer's distinct output section
    ///   for `'a` that supports 32-bit atomic loads.
    /// - Both mappings use the same Normal cache and shareability policy for
    ///   all aliases of the shared backing and remain coherent for this
    ///   protocol's atomic accesses and fences. Matching Normal non-cacheable
    ///   and matching Normal write-back inner-shareable mappings are supported;
    ///   Device mappings are not permitted. Write-back callers must provide a
    ///   host and peer topology in which every alias is coherent.
    /// - Both pointers are 256-byte aligned and their ranges do not overlap.
    /// - The peer uses the same layout and the mapping remains alive until the
    ///   port and every endpoint returned from it are dropped.
    /// - No code outside this protocol performs ordinary reads or writes of
    ///   the channel header, cursors, or slots. The local owner must drop every
    ///   endpoint derived from this output before invalidating or replacing its
    ///   session. Peer endpoints may remain live because their read-only
    ///   owner-only atomic loads observe invalidation and incarnation changes.
    /// - The device layer invalidates doorbells and State before remapping or
    ///   releasing either output section.
    ///
    /// The peer mapping is consumed through shared `AtomicU32` loads only, with
    /// no store or read-modify-write operation. Supported targets must provide
    /// 32-bit atomics and the Rust guaranteed small-atomic load behavior on
    /// read-only memory; Acquire reads use a Relaxed load followed by an
    /// Acquire fence. If a host alias participates, the device layer is
    /// responsible for its coherency with these mappings and for keeping it
    /// alive for `'a`. This protocol performs no cache maintenance for
    /// incoherent aliases.
    pub unsafe fn attach(
        local_output: *mut u8,
        local_output_len: usize,
        peer_output: *const u8,
        peer_output_len: usize,
    ) -> Result<Self, IvshmemMessageError> {
        // SAFETY: the caller provides the complete safety contract documented
        // on `attach_with_features`.
        unsafe {
            Self::attach_with_features(
                local_output,
                local_output_len,
                peer_output,
                peer_output_len,
                IvshmemFeatures::NONE,
            )
        }
    }

    /// Attaches one local writable output region and one peer read-only region,
    /// explicitly requesting optional Message V1 capabilities.
    ///
    /// The requested features are not effective until
    /// [`Self::begin_session`] publishes them with the next incarnation. The
    /// peer must request the same feature before it appears in
    /// [`IvshmemFeatureNegotiation::enabled`]. Unknown peer bits are ignored.
    ///
    /// The base transport interprets only the first 8192 bytes, the zero-hole
    /// two-page channel. When the payload-descriptor feature is negotiated,
    /// bytes from 8192 through the end of both attached ranges form the bounded
    /// direct-payload window. Other bytes remain outside this protocol.
    ///
    /// # Safety
    ///
    /// The safety contract is the same as [`Self::attach`]:
    ///
    /// - `local_output..local_output + local_output_len` is a valid, writable
    ///   Normal shared-memory mapping for `'a` that supports 32-bit atomic
    ///   loads and stores, and the caller has exclusive protocol ownership of
    ///   that output section.
    /// - `peer_output..peer_output + peer_output_len` is a valid read-only
    ///   Normal shared-memory mapping of the peer's distinct output section
    ///   for `'a` that supports 32-bit atomic loads.
    /// - Both mappings have compatible cacheability and shareability
    ///   attributes and remain coherent for this protocol's atomic accesses
    ///   and fences. Matching Normal non-cacheable and matching Normal
    ///   write-back inner-shareable mappings are supported; Device mappings are
    ///   not permitted. Write-back callers must provide a host and peer
    ///   topology in which every alias is coherent.
    /// - Both pointers are 256-byte aligned and their ranges do not overlap.
    /// - The peer uses the same base layout and the mapping remains alive until
    ///   the port and every endpoint returned from it are dropped.
    /// - No code outside this protocol performs ordinary reads or writes of
    ///   the channel header, cursors, or slots. The local owner must drop every
    ///   endpoint derived from this output before invalidating or replacing its
    ///   session. Peer endpoints may remain live because their read-only
    ///   owner-only atomic loads observe invalidation and incarnation changes.
    /// - The device layer invalidates doorbells and State before remapping or
    ///   releasing either output section.
    ///
    /// As with [`Self::attach`], the peer mapping is consumed through shared
    /// `AtomicU32` loads only. The device layer remains responsible for host
    /// alias coherency and any required cache maintenance.
    pub unsafe fn attach_with_features(
        local_output: *mut u8,
        local_output_len: usize,
        peer_output: *const u8,
        peer_output_len: usize,
        requested_features: IvshmemFeatures,
    ) -> Result<Self, IvshmemMessageError> {
        let local_start = validate_region(
            IvshmemRegionRole::LocalOutput,
            local_output.cast_const(),
            local_output_len,
        )?;
        let peer_start =
            validate_region(IvshmemRegionRole::PeerOutput, peer_output, peer_output_len)?;
        let local_end = local_start.checked_add(local_output_len).ok_or(
            IvshmemMessageError::RegionRangeOverflow {
                role: IvshmemRegionRole::LocalOutput,
            },
        )?;
        let peer_end = peer_start.checked_add(peer_output_len).ok_or(
            IvshmemMessageError::RegionRangeOverflow {
                role: IvshmemRegionRole::PeerOutput,
            },
        )?;
        if local_start < peer_end && peer_start < local_end {
            return Err(IvshmemMessageError::OverlappingRegions);
        }

        Ok(Self {
            local: IvshmemLocalChannel::new(local_output.cast_const()),
            peer: IvshmemPeerChannel::new(peer_output),
            local_output_len,
            peer_output_len,
            requested_features,
            local_incarnation: None,
            local_epoch: 0,
            peer_epoch: None,
            connected: false,
        })
    }

    /// Attaches exactly one per-peer lane of two multi-peer owner outputs.
    ///
    /// This is the guarded entry point for [`IvshmemLaneLayout`] profiles. It
    /// replaces the raw lengths of [`Self::attach_with_features`] with the
    /// layout's lane stride, so a caller that passes the whole owner output
    /// range by mistake is rejected instead of attaching several lanes as one
    /// channel.
    ///
    /// # Safety
    ///
    /// The contract is the same as [`Self::attach_with_features`], with two
    /// additions:
    ///
    /// - `local_output` and `peer_output` are the starts of the two directed
    ///   lane ranges of this pair inside their owner outputs, as returned by
    ///   [`IvshmemLaneLayout::lane_range`], and both ranges belong to the same
    ///   link profile that produced `layout`.
    /// - Both lane ranges remain mapped for `'a`, and this peer remains the
    ///   sole writer of its own lane.
    pub unsafe fn attach_lane(
        local_output: *mut u8,
        local_lane_len: usize,
        peer_output: *const u8,
        peer_lane_len: usize,
        layout: IvshmemLaneLayout,
        requested_features: IvshmemFeatures,
    ) -> Result<Self, IvshmemMessageError> {
        let lane_stride = layout.lane_stride();
        if local_lane_len != lane_stride || peer_lane_len != lane_stride {
            return Err(IvshmemMessageError::LaneLengthMismatch {
                local: local_lane_len,
                peer: peer_lane_len,
                lane_stride,
            });
        }
        // SAFETY: the caller supplies the `attach_with_features` contract for
        // both lane mappings after the lane-length check above bounded them.
        unsafe {
            Self::attach_with_features(
                local_output,
                local_lane_len,
                peer_output,
                peer_lane_len,
                requested_features,
            )
        }
    }

    /// Publishes a new nonzero incarnation, requested feature bitmap, and
    /// resets local cursors.
    ///
    /// A fresh backing is a new session domain and starts from one. Reusing the
    /// same backing increments the previous incarnation and returns
    /// [`IvshmemMessageError::IncarnationExhausted`] rather than wrapping to
    /// zero.
    ///
    /// # Safety
    ///
    /// The caller must be the sole initializer of the local output region for
    /// this generation. No endpoint derived from this local output may remain
    /// live; peer endpoints need not quiesce and observe the new incarnation
    /// through owner-only atomic reads. No other code may concurrently update
    /// the local header, cursors, or slots.
    pub unsafe fn begin_session(&mut self) -> Result<NonZeroU32, IvshmemMessageError> {
        // SAFETY: this forwards the caller's initialization contract unchanged.
        unsafe { self.begin_session_with_epoch(0) }
    }

    /// Publishes a new nonzero incarnation together with `local_epoch`.
    ///
    /// The epoch is the peer-slot generation the device layer observed for
    /// this output, or `0` when the device does not publish one. Publishing it
    /// in the channel header lets the peer reject a rebuilt slot that restarts
    /// its incarnation counter, because a restarted peer almost never keeps the
    /// same epoch. [`Self::begin_session`] is the zero-epoch wrapper.
    ///
    /// # Safety
    ///
    /// The contract is the same as [`Self::begin_session`].
    pub unsafe fn begin_session_with_epoch(
        &mut self,
        local_epoch: u64,
    ) -> Result<NonZeroU32, IvshmemMessageError> {
        if self.connected {
            return Err(IvshmemMessageError::SessionAlreadyConnected);
        }
        let current = self.local.incarnation();
        let next = NonZeroU32::new(current.wrapping_add(1))
            .ok_or(IvshmemMessageError::IncarnationExhausted { current })?;
        self.local
            .publish_session(next.get(), self.requested_features.bits(), local_epoch);
        self.local_incarnation = Some(next);
        self.local_epoch = local_epoch;
        self.peer_epoch = None;
        Ok(next)
    }

    /// Returns the optional features this port will request in
    /// [`Self::begin_session`].
    pub const fn requested_features(&self) -> IvshmemFeatures {
        self.requested_features
    }

    /// Publishes an invalid session after all local endpoints are dropped.
    ///
    /// The incarnation, cursors, and slot contents are left intact. A later
    /// port over the same backing therefore reads the previous incarnation and
    /// advances it in [`Self::begin_session`]. Peers observe the invalid state
    /// as a changed or lost session through read-only atomic loads.
    ///
    /// # Safety
    ///
    /// Every endpoint returned by [`Self::try_connect`] from this port must be
    /// dropped, and the caller must still hold exclusive protocol ownership of
    /// the local output section. No concurrent protocol operation or reset may
    /// access the local header, cursors, or slots.
    pub unsafe fn invalidate_session(&mut self) {
        self.local.invalidate_session();
        self.local_incarnation = None;
        self.peer_epoch = None;
        self.connected = false;
    }

    /// Advances the nonblocking incarnation handshake.
    ///
    /// Both peers must call this until it returns [`IvshmemSessionState::Ready`].
    /// The method performs no waits and sends no doorbell; the upper layer may
    /// poll it after device State changes or notifications. Starting A before B
    /// leaves A in [`IvshmemSessionState::WaitingForPeer`], so a later B can
    /// complete the same handshake.
    pub fn poll_handshake(&mut self) -> Result<IvshmemSessionState, IvshmemMessageError> {
        let Some(expected_local) = self.local_incarnation else {
            return Ok(IvshmemSessionState::NotStarted);
        };
        let Some(local) = self.local.read_header() else {
            return Ok(IvshmemSessionState::LocalChanged {
                expected: expected_local,
                observed: NonZeroU32::new(self.local.incarnation()),
            });
        };
        validate_header(IvshmemRegionRole::LocalOutput, local)?;
        if local.incarnation != expected_local.get() {
            return Ok(IvshmemSessionState::LocalChanged {
                expected: expected_local,
                observed: NonZeroU32::new(local.incarnation),
            });
        }

        if local.local_epoch != self.local_epoch {
            return Ok(IvshmemSessionState::LocalChanged {
                expected: expected_local,
                observed: NonZeroU32::new(local.incarnation),
            });
        }

        if self.connected {
            return self.connected_state(expected_local, local);
        }

        let Some(peer) = self.stable_peer_header()? else {
            return Ok(IvshmemSessionState::WaitingForPeer {
                local: expected_local,
            });
        };
        validate_header(IvshmemRegionRole::PeerOutput, peer)?;

        let Some(peer_incarnation) = NonZeroU32::new(peer.incarnation) else {
            return Ok(IvshmemSessionState::WaitingForPeer {
                local: expected_local,
            });
        };
        if local.peer_incarnation != peer.incarnation {
            self.local.acknowledge_peer(peer.incarnation);
            return Ok(IvshmemSessionState::WaitingForPeerAcknowledgement {
                local: expected_local,
                peer: peer_incarnation,
            });
        }

        if peer.peer_incarnation == expected_local.get()
            && peer.acknowledged()
            && cursor_windows_match(local.tx_tail, peer.rx_head, peer.tx_tail, local.rx_head)
        {
            Ok(IvshmemSessionState::Ready {
                local: expected_local,
                peer: peer_incarnation,
            })
        } else if peer.peer_incarnation == expected_local.get() && peer.acknowledged() {
            Ok(IvshmemSessionState::SessionLost {
                local: expected_local,
                peer: peer_incarnation,
            })
        } else {
            Ok(IvshmemSessionState::WaitingForPeerAcknowledgement {
                local: expected_local,
                peer: peer_incarnation,
            })
        }
    }

    /// Returns the current handshake/session state without changing it.
    pub fn session_state(&self) -> Result<IvshmemSessionState, IvshmemMessageError> {
        let Some(expected_local) = self.local_incarnation else {
            return Ok(IvshmemSessionState::NotStarted);
        };
        let Some(local) = self.local.read_header() else {
            return Ok(IvshmemSessionState::LocalChanged {
                expected: expected_local,
                observed: NonZeroU32::new(self.local.incarnation()),
            });
        };
        validate_header(IvshmemRegionRole::LocalOutput, local)?;
        if local.incarnation != expected_local.get() {
            return Ok(IvshmemSessionState::LocalChanged {
                expected: expected_local,
                observed: NonZeroU32::new(local.incarnation),
            });
        }

        let Some(expected_peer) = NonZeroU32::new(local.peer_incarnation) else {
            return Ok(IvshmemSessionState::WaitingForPeer {
                local: expected_local,
            });
        };
        let Some(peer) = self.peer.read_session() else {
            return Ok(IvshmemSessionState::PeerChanged {
                local: expected_local,
                expected_peer,
                observed_peer: None,
            });
        };
        if peer.incarnation != expected_peer.get() {
            return Ok(IvshmemSessionState::PeerChanged {
                local: expected_local,
                expected_peer,
                observed_peer: NonZeroU32::new(peer.incarnation),
            });
        }
        if local.local_epoch != self.local_epoch
            || self
                .peer_epoch
                .is_some_and(|epoch| peer.local_epoch != epoch)
            || !cursor_windows_match(local.tx_tail, peer.rx_head, peer.tx_tail, local.rx_head)
        {
            return Ok(IvshmemSessionState::SessionLost {
                local: expected_local,
                peer: expected_peer,
            });
        }
        if peer.peer_incarnation == expected_local.get() && peer.acknowledged() {
            return Ok(IvshmemSessionState::Ready {
                local: expected_local,
                peer: expected_peer,
            });
        }
        if self.connected {
            Ok(IvshmemSessionState::PeerAcknowledgementLost {
                local: expected_local,
                peer: expected_peer,
            })
        } else {
            Ok(IvshmemSessionState::WaitingForPeerAcknowledgement {
                local: expected_local,
                peer: expected_peer,
            })
        }
    }

    /// Returns whether this port still has a reciprocal, ready session.
    pub fn is_session_current(&self) -> bool {
        matches!(self.session_state(), Ok(IvshmemSessionState::Ready { .. }))
    }

    /// Returns the negotiated optional features for the current ready session.
    ///
    /// The result is `None` while the session is not ready or while either
    /// bitmap is not owned by the incarnation currently visible in its header.
    /// A peer restart invalidates the result immediately; no negotiation is
    /// cached across incarnations.
    pub fn negotiated_features(
        &self,
    ) -> Result<Option<IvshmemFeatureNegotiation>, IvshmemMessageError> {
        let IvshmemSessionState::Ready { local, peer } = self.session_state()? else {
            return Ok(None);
        };
        self.feature_negotiation_for(local, peer)
    }

    /// Returns the Message V1 endpoints after both incarnation acknowledgements
    /// become visible.
    ///
    /// The sender reads the peer's RX head, writes only the local TX tail/slots,
    /// and emits Message V1 without duplicating its codec. The receiver reads
    /// only the peer's TX tail/slots and writes the local RX head. After this
    /// method succeeds, the port is permanently bound to the returned session;
    /// later handshake polls may report that session stale but never re-match it.
    pub fn try_connect(&mut self) -> Result<IvshmemEndpoints<'a>, IvshmemMessageError> {
        self.try_connect_with_features()
            .map(|(endpoints, _negotiation)| endpoints)
    }

    /// Returns endpoints together with the feature negotiation snapshot that
    /// authorized them.
    ///
    /// Consumers that may use an extension should use this entry point and
    /// retain the returned negotiation snapshot. `try_connect` remains the
    /// no-result compatibility wrapper.
    pub fn try_connect_with_features(
        &mut self,
    ) -> Result<(IvshmemEndpoints<'a>, IvshmemFeatureNegotiation), IvshmemMessageError> {
        if self.connected {
            return Err(IvshmemMessageError::SessionAlreadyConnected);
        }
        let state = self.poll_handshake()?;
        let IvshmemSessionState::Ready { local, peer } = state else {
            return Err(IvshmemMessageError::SessionNotReady { state });
        };
        let negotiation = self
            .feature_negotiation_for(local, peer)?
            .ok_or(IvshmemMessageError::SessionNotReady { state })?;
        let Some(peer_epoch) = self
            .peer
            .read_session()
            .filter(|header| header.incarnation == peer.get())
            .map(|header| header.local_epoch)
        else {
            return Err(IvshmemMessageError::SessionNotReady { state });
        };
        self.peer_epoch = Some(peer_epoch);
        self.connected = true;
        Ok((
            IvshmemEndpoints::new(IvshmemSessionGuard::new(
                self.local,
                self.peer,
                local.get(),
                peer.get(),
                self.local_epoch,
                peer_epoch,
            )),
            negotiation,
        ))
    }

    fn stable_peer_header(&self) -> Result<Option<IvshmemHeader>, IvshmemMessageError> {
        let Some(first) = self.peer.read_header() else {
            return Ok(None);
        };
        validate_header(IvshmemRegionRole::PeerOutput, first)?;
        let Some(second) = self.peer.read_header() else {
            return Ok(None);
        };
        validate_header(IvshmemRegionRole::PeerOutput, second)?;
        Ok(
            (first.incarnation == second.incarnation && first.local_epoch == second.local_epoch)
                .then_some(second),
        )
    }

    fn connected_state(
        &self,
        expected_local: NonZeroU32,
        local: IvshmemHeader,
    ) -> Result<IvshmemSessionState, IvshmemMessageError> {
        let Some(local_incarnation) = NonZeroU32::new(local.incarnation) else {
            return Ok(IvshmemSessionState::LocalChanged {
                expected: expected_local,
                observed: None,
            });
        };
        let Some(expected_peer) = NonZeroU32::new(local.peer_incarnation) else {
            return Ok(IvshmemSessionState::WaitingForPeer {
                local: local_incarnation,
            });
        };
        let Some(peer) = self.peer.read_session() else {
            return Ok(IvshmemSessionState::PeerChanged {
                local: local_incarnation,
                expected_peer,
                observed_peer: None,
            });
        };
        if peer.incarnation != expected_peer.get() {
            return Ok(IvshmemSessionState::PeerChanged {
                local: local_incarnation,
                expected_peer,
                observed_peer: NonZeroU32::new(peer.incarnation),
            });
        }
        if local.local_epoch != self.local_epoch
            || self
                .peer_epoch
                .is_some_and(|epoch| peer.local_epoch != epoch)
            || !cursor_windows_match(local.tx_tail, peer.rx_head, peer.tx_tail, local.rx_head)
        {
            return Ok(IvshmemSessionState::SessionLost {
                local: local_incarnation,
                peer: expected_peer,
            });
        }
        if peer.peer_incarnation != local_incarnation.get() || !peer.acknowledged() {
            return Ok(IvshmemSessionState::PeerAcknowledgementLost {
                local: local_incarnation,
                peer: expected_peer,
            });
        }
        Ok(IvshmemSessionState::Ready {
            local: local_incarnation,
            peer: expected_peer,
        })
    }

    fn feature_negotiation_for(
        &self,
        expected_local: NonZeroU32,
        expected_peer: NonZeroU32,
    ) -> Result<Option<IvshmemFeatureNegotiation>, IvshmemMessageError> {
        let Some(local) = self.local.read_header() else {
            return Ok(None);
        };
        validate_header(IvshmemRegionRole::LocalOutput, local)?;
        let Some(peer) = self.peer.read_header() else {
            return Ok(None);
        };
        validate_header(IvshmemRegionRole::PeerOutput, peer)?;

        if local.incarnation != expected_local.get()
            || peer.incarnation != expected_peer.get()
            || local.peer_incarnation != expected_peer.get()
            || peer.peer_incarnation != expected_local.get()
            || !local.acknowledged()
            || !peer.acknowledged()
        {
            return Ok(None);
        }

        let local_features = if local.feature_incarnation == local.incarnation {
            IvshmemFeatures::from_bits(local.features)
        } else {
            IvshmemFeatures::NONE
        };
        let peer_features = if peer.feature_incarnation == peer.incarnation {
            IvshmemFeatures::from_bits(peer.features)
        } else {
            IvshmemFeatures::NONE
        };
        Ok(Some(IvshmemFeatureNegotiation::new(
            local_features,
            peer_features,
        )))
    }
}

impl Drop for IvshmemMessagePort<'_> {
    /// Invalidates this port's published session when it is still current.
    ///
    /// Dropping a port without an explicit [`Self::invalidate_session`] would
    /// otherwise leave a `SEEKING`/`ACKNOWLEDGED` header behind, and the peer
    /// would keep reading cursors that this side no longer maintains. The drop
    /// only revokes the session: it never advances the incarnation, resets the
    /// cursors, or clears slots, so a later port over the same backing still
    /// observes and increments the preserved incarnation.
    fn drop(&mut self) {
        if let Some(incarnation) = self.local_incarnation.take() {
            self.local.invalidate_if_current(incarnation.get());
        }
        self.peer_epoch = None;
        self.connected = false;
    }
}

fn validate_region(
    role: IvshmemRegionRole,
    pointer: *const u8,
    length: usize,
) -> Result<usize, IvshmemMessageError> {
    let address = pointer.addr();
    if address == 0 {
        return Err(IvshmemMessageError::NullRegion { role });
    }
    if !address.is_multiple_of(IVSHMEM_MESSAGE_ALIGNMENT) {
        return Err(IvshmemMessageError::MisalignedRegion {
            role,
            alignment: IVSHMEM_MESSAGE_ALIGNMENT,
        });
    }
    if length < IVSHMEM_MESSAGE_CHANNEL_SIZE {
        return Err(IvshmemMessageError::RegionTooSmall {
            role,
            required: IVSHMEM_MESSAGE_CHANNEL_SIZE,
            provided: length,
        });
    }
    address
        .checked_add(length)
        .ok_or(IvshmemMessageError::RegionRangeOverflow { role })?;
    Ok(address)
}

/// Returns whether both ring cursor pairs stay inside one channel capacity.
///
/// Each side writes only its own TX tail and reads only the peer's TX tail, so
/// a healthy session never publishes more than [`IVSHMEM_RING_CAPACITY`] slots
/// in either direction. A rebuilt peer that restarts its incarnation counter
/// from one while a stale cursor survives into the new session breaks this
/// window immediately, which lets both peers reject the impostor session
/// instead of reporting [`IvshmemSessionState::Ready`].
fn cursor_windows_match(
    local_tx_tail: u32,
    peer_rx_head: u32,
    peer_tx_tail: u32,
    local_rx_head: u32,
) -> bool {
    local_tx_tail.wrapping_sub(peer_rx_head) as usize <= IVSHMEM_RING_CAPACITY
        && peer_tx_tail.wrapping_sub(local_rx_head) as usize <= IVSHMEM_RING_CAPACITY
}

fn validate_header(
    role: IvshmemRegionRole,
    header: IvshmemHeader,
) -> Result<(), IvshmemMessageError> {
    if !header.layout_matches() {
        return Err(IvshmemMessageError::UnsupportedLayout {
            role,
            magic: header.magic,
            version: header.version,
            header_size: header.header_size,
            channel_size: header.channel_size,
            slot_size: header.slot_size,
            slot_count: header.slot_count,
            session_state: header.session_state,
        });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
