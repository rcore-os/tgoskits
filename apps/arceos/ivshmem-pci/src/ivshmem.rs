use core::{cell::Cell, cmp, mem, num::NonZeroU32};

use ax_std::{
    thread,
    time::{Duration, Instant},
};
use axivshmem::{
    IVSHMEM_DEFAULT_FALLBACK_POLL_ROUNDS, IVSHMEM_LANE_MAX_PEERS, IVSHMEM_LANE_PAYLOAD_OFFSET,
    IvshmemFeatures, IvshmemMessageError, IvshmemMessagePort, IvshmemMessageReceiver,
    IvshmemMessageSender, IvshmemMessageTransferError, IvshmemPayloadError, IvshmemPayloadSession,
    IvshmemPayloadView, IvshmemSessionState, PeerEpochTracker,
};
use thiserror::Error;

use crate::{
    EVENT_STATUS_DOORBELL, EVENT_STATUS_PEER_EPOCH, IvshmemLayout, IvshmemPciDevice,
    IvshmemPciError,
    record::{MessageRecordEndpoint, RecordProgress},
};

const EXPECTED_MAX_PEERS: u32 = 2;
const MAX_PROFILE_PEERS: usize = IVSHMEM_LANE_MAX_PEERS as usize;
const PUBLISHER_PEER_ID: u32 = 0;
const SUBSCRIBER_PEER_ID: u32 = 1;
const DOORBELL_VECTOR: u16 = 0;
const HANDSHAKE_POLL_DELAY: Duration = Duration::from_millis(1);
const RECORD_POLL_DELAY: Duration = Duration::from_millis(1);
const SHARED_POLL_BUDGET: usize = IVSHMEM_DEFAULT_FALLBACK_POLL_ROUNDS;
const _: () = assert!(SHARED_POLL_BUDGET >= IVSHMEM_MAX_TIMEOUT_MS as usize);
/// Event Status bits that can wake a session: peer data and peer epoch.
const WAKE_EVENTS: u32 = EVENT_STATUS_DOORBELL | EVENT_STATUS_PEER_EPOCH;

/// Maximum payload carried by one unified IVSHMEM message.
pub const IVSHMEM_MAX_RECORD_BYTES: usize = 48;
/// Maximum accepted timeout for a unified IVSHMEM operation.
pub const IVSHMEM_MAX_TIMEOUT_MS: i32 = 60_000;

const _: () = assert!(IVSHMEM_MAX_RECORD_BYTES <= axivshmem::IVSHMEM_SLOT_FRAGMENT_CAPACITY);

/// Legacy two-peer diagnostic role.
///
/// The unified message API derives this value from discovery. The explicit
/// constructor remains available for the controlled publisher/subscriber
/// fragment regression. Multi-peer sessions select their destination by peer
/// id and do not use this role for routing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IvshmemPeerRole {
    /// Request producer at peer slot zero.
    Publisher,
    /// Request consumer and response producer at peer slot one.
    Subscriber,
}

impl IvshmemPeerRole {
    const fn peer_id(self) -> u32 {
        match self {
            Self::Publisher => PUBLISHER_PEER_ID,
            Self::Subscriber => SUBSCRIBER_PEER_ID,
        }
    }

    /// Stable role name used in runtime diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Publisher => "publisher",
            Self::Subscriber => "subscriber",
        }
    }

    const fn from_peer_id(peer_id: u32) -> Self {
        if peer_id == SUBSCRIBER_PEER_ID {
            Self::Subscriber
        } else {
            Self::Publisher
        }
    }
}

/// Exclusive ownership of one logical peer lane.
///
/// The lane belongs to exactly one writable Message V1 session at a time
/// because this guest is the sole writer of that output section. `Drop` frees
/// the lane, and its owner releases the lane only after dropping the endpoints
/// derived from the port and withdrawing the published generation, so a later
/// open publishes the next incarnation instead of inheriting the old session.
struct SessionLease<'a> {
    in_use: &'a Cell<bool>,
}

impl<'a> SessionLease<'a> {
    fn acquire(in_use: &'a Cell<bool>) -> Result<Self, IvshmemDeviceError> {
        if in_use.replace(true) {
            return Err(IvshmemDeviceError::SessionAlreadyOpen);
        }
        Ok(Self { in_use })
    }
}

impl Drop for SessionLease<'_> {
    fn drop(&mut self) {
        self.in_use.set(false);
    }
}

/// Message V1 port plus the device lane lease that owns its output section.
///
/// The port is the only writer of its lane and the lease frees that lane again,
/// so a session ends in one order: the owner drops the sender and receiver
/// derived from the port, [`Self::release`] withdraws the published generation
/// and wakes the peer, and dropping `_lease` lets the lane start the next
/// session. The `_lease` field is held for that release only.
struct IvshmemPortSession<'a> {
    port: IvshmemMessagePort<'a>,
    _lease: SessionLease<'a>,
    released: bool,
}

impl<'a> IvshmemPortSession<'a> {
    const fn new(port: IvshmemMessagePort<'a>, lease: SessionLease<'a>) -> Self {
        Self {
            port,
            _lease: lease,
            released: false,
        }
    }

    fn port(&self) -> &IvshmemMessagePort<'a> {
        &self.port
    }

    fn port_mut(&mut self) -> &mut IvshmemMessagePort<'a> {
        &mut self.port
    }

    /// Withdraws the generation this session published and wakes the peer.
    ///
    /// Callers drop the Message V1 endpoints derived from the port first. Only a
    /// generation this port owns is withdrawn, because the lane lease admits one
    /// session per lane. The doorbell wakes the peer, which then re-reads the
    /// withdrawn header; it is a hint, so a failing doorbell is reported to the
    /// caller and never keeps the lane.
    fn release(&mut self, device: &IvshmemDevice, peer_id: u16) -> Result<(), IvshmemPciError> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        // SAFETY: both callers drop every endpoint derived from this port before
        // releasing, and this session owns the sole local protocol handle.
        unsafe { self.port.invalidate_session() };
        device.ring_peer(peer_id)
    }
}

/// Observes the host-owned peer epoch while tolerating a peer that has not
/// attached yet.
///
/// The comparison rule is the shared [`PeerEpochTracker`]: the first nonzero
/// value becomes the accepted epoch, and any later different value latches the
/// session as lost.
#[derive(Clone, Copy, Default)]
struct PeerEpoch {
    tracker: Option<PeerEpochTracker>,
}

impl PeerEpoch {
    fn observe(&mut self, device: &IvshmemDevice, peer_id: u16) -> Result<(), IvshmemDeviceError> {
        let observed = device.peer_epoch(peer_id)?;
        // The hardware contract reserves zero for an epoch that has not been
        // published yet, so a late peer may attach after this endpoint. Keep
        // waiting for the first stable nonzero value instead of treating zero
        // as a generation change.
        if observed == 0 {
            return Ok(());
        }
        let Some(tracker) = self.tracker.as_mut() else {
            self.tracker = Some(PeerEpochTracker::new(observed));
            return Ok(());
        };
        if tracker.observe(observed) {
            return Ok(());
        }
        Err(IvshmemDeviceError::PeerEpochChanged {
            expected: tracker.initial(),
            observed,
        })
    }

    fn is_current(&self, device: &IvshmemDevice, peer_id: u16) -> Result<bool, IvshmemDeviceError> {
        let observed = device.peer_epoch(peer_id)?;
        // `PeerEpochTracker` is `Copy`, so a probe never latches loss here; the
        // next `observe` call reports the change through its own path.
        Ok(match self.tracker {
            Some(mut tracker) => observed == 0 || tracker.observe(observed),
            None => true,
        })
    }
}

/// Configured ArceOS IVSHMEM device.
///
/// Each remote logical peer has an independent lane lease. Multiple immutable
/// borrows of this device may create sessions for different peers, while a
/// second session for the same peer is rejected. A lane is released whenever its
/// session ends - explicitly, on a handshake timeout, or by dropping the session
/// handle - so the next open publishes the following incarnation and the peer
/// reopens its own session. `Cell` deliberately keeps the device local to one
/// execution context; this does not make IVSHMEM handles shareable across threads.
pub struct IvshmemDevice {
    device: IvshmemPciDevice,
    role: IvshmemPeerRole,
    lanes: [Cell<bool>; MAX_PROFILE_PEERS],
}

impl IvshmemDevice {
    /// Discovers the ivshmem endpoint and derives a supported pair or
    /// message-lane profile from its AXIV capability.
    pub fn discover() -> Result<Self, IvshmemDeviceError> {
        Ok(Self::from_device(IvshmemPciDevice::discover_auto()?))
    }

    /// Discovers the configured two-peer ivshmem endpoint for `role`.
    ///
    /// The adapter validates the hardware peer assignment, so applications do
    /// not select or interpret raw peer slots.
    pub fn open(role: IvshmemPeerRole) -> Result<Self, IvshmemDeviceError> {
        let device = Self::discover_two_peer()?;
        if device.peer_id() != role.peer_id() {
            return Err(IvshmemDeviceError::RoleMismatch {
                role,
                expected: role.peer_id(),
                actual: device.peer_id(),
            });
        }
        Ok(Self::from_device(device))
    }

    fn from_device(device: IvshmemPciDevice) -> Self {
        let role = IvshmemPeerRole::from_peer_id(device.peer_id());
        Self {
            device,
            role,
            lanes: core::array::from_fn(|_| Cell::new(false)),
        }
    }

    fn discover_two_peer() -> Result<IvshmemPciDevice, IvshmemDeviceError> {
        let device = IvshmemPciDevice::discover(IvshmemLayout::two_peer())?;
        if device.max_peers() != EXPECTED_MAX_PEERS {
            return Err(IvshmemDeviceError::UnexpectedPeerCount {
                expected: EXPECTED_MAX_PEERS,
                actual: device.max_peers(),
            });
        }
        Ok(device)
    }

    const fn is_pair_profile(&self) -> bool {
        self.device.max_peers() == EXPECTED_MAX_PEERS && !self.device.uses_message_lanes()
    }

    const fn is_message_lane_profile(&self) -> bool {
        self.device.max_peers() >= 3 && self.device.uses_message_lanes()
    }

    fn local_peer_id(&self) -> u16 {
        self.device.peer_id() as u16
    }

    fn remote_peer_id(&self, peer_id: u16) -> Result<u32, IvshmemDeviceError> {
        let local_peer_id = self.local_peer_id();
        let max_peers = self.device.max_peers() as u16;
        if peer_id >= max_peers || peer_id == local_peer_id {
            return Err(IvshmemDeviceError::InvalidPeer {
                peer_id,
                local_peer_id,
                max_peers,
            });
        }
        Ok(u32::from(peer_id))
    }

    const fn pair_remote_peer_id(&self) -> u16 {
        if self.device.peer_id() == PUBLISHER_PEER_ID {
            SUBSCRIBER_PEER_ID as u16
        } else {
            PUBLISHER_PEER_ID as u16
        }
    }

    /// Returns the configured logical device profile.
    pub const fn info(&self) -> IvshmemDeviceInfo {
        IvshmemDeviceInfo {
            role: self.role,
            peer_id: self.device.peer_id(),
            max_peers: self.device.max_peers(),
        }
    }

    /// Creates the pair profile's Message V1 endpoint and publishes its
    /// incarnation.
    pub fn open_endpoint(&self) -> Result<IvshmemPendingEndpoint<'_>, IvshmemDeviceError> {
        if self.is_message_lane_profile() {
            return Err(IvshmemDeviceError::PeerRequired {
                max_peers: self.device.max_peers(),
            });
        }
        if !self.is_pair_profile() {
            return Err(IvshmemDeviceError::UnsupportedProfile {
                max_peers: self.device.max_peers(),
                message_lanes: self.device.uses_message_lanes(),
            });
        }
        self.open_peer_endpoint(self.pair_remote_peer_id())
    }

    /// Creates one logical peer lane while preserving the device's shared
    /// borrow.
    fn open_peer_endpoint(
        &self,
        peer_id: u16,
    ) -> Result<IvshmemPendingEndpoint<'_>, IvshmemDeviceError> {
        if !self.is_pair_profile() && !self.is_message_lane_profile() {
            return Err(IvshmemDeviceError::UnsupportedProfile {
                max_peers: self.device.max_peers(),
                message_lanes: self.device.uses_message_lanes(),
            });
        }
        let target = self.remote_peer_id(peer_id)?;
        let lease = SessionLease::acquire(&self.lanes[usize::from(peer_id)])?;
        let local_peer_id = self.device.peer_id();
        let (local_output, peer_output) = if self.device.uses_message_lanes() {
            (
                self.device.lane_output(local_peer_id, target)?,
                self.device.lane_output(target, local_peer_id)?,
            )
        } else {
            (self.device.own_output()?, self.device.output(target)?)
        };
        let requested_features = if self.device.uses_message_lanes()
            && local_output.len() > IVSHMEM_LANE_PAYLOAD_OFFSET
            && peer_output.len() > IVSHMEM_LANE_PAYLOAD_OFFSET
        {
            IvshmemFeatures::PAYLOAD_DESCRIPTOR
        } else {
            IvshmemFeatures::NONE
        };
        let lane_layout = self
            .device
            .uses_message_lanes()
            .then(|| self.device.layout().lane_layout())
            .transpose()?;
        // SAFETY: `IvshmemDevice` owns the BAR2 mapping. The lease selects exactly
        // one target lane, the local view is writable and exclusively owned by
        // this guest, and the target view is consumed read-only. Lane ranges
        // are disjoint and both views stay alive for `'a`. `attach_lane`
        // re-checks both views against the profile's lane stride so a whole
        // owner output can never be attached as one lane channel.
        let mut port = match lane_layout {
            Some(layout) => unsafe {
                IvshmemMessagePort::attach_lane(
                    local_output.as_ptr(),
                    local_output.len(),
                    peer_output.as_const_ptr(),
                    peer_output.len(),
                    layout,
                    requested_features,
                )
            },
            None => unsafe {
                IvshmemMessagePort::attach_with_features(
                    local_output.as_ptr(),
                    local_output.len(),
                    peer_output.as_const_ptr(),
                    peer_output.len(),
                    requested_features,
                )
            },
        }?;
        // The header epoch is the host-owned generation of this guest's own
        // slot, so a peer that observes a rebuilt slot rejects this session
        // even when the incarnation counter restarted.
        let local_epoch = self.device.peer_epoch(local_peer_id)?;
        // SAFETY: the attach contract above established exclusive local output
        // ownership for this target lane and no endpoint exists for the lane.
        let local_incarnation = unsafe { port.begin_session_with_epoch(local_epoch) }?;
        Ok(IvshmemPendingEndpoint {
            device: self,
            peer_id,
            session: Some(IvshmemPortSession::new(port, lease)),
            local_incarnation,
            observed_event: false,
            peer_epoch: PeerEpoch::default(),
            previous_state: None,
        })
    }

    fn ring_peer(&self, peer_id: u16) -> Result<(), IvshmemPciError> {
        self.device
            .ring_doorbell(u32::from(peer_id), DOORBELL_VECTOR)
    }

    fn take_events(&self, mask: u32) -> Result<u32, IvshmemPciError> {
        self.device.take_events(mask)
    }

    fn peer_epoch(&self, peer_id: u16) -> Result<u64, IvshmemPciError> {
        self.device.peer_epoch(u32::from(peer_id))
    }
}

/// Device identity visible to the application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemDeviceInfo {
    role: IvshmemPeerRole,
    peer_id: u32,
    max_peers: u32,
}

impl IvshmemDeviceInfo {
    /// Legacy two-peer diagnostic role.
    pub const fn role(self) -> IvshmemPeerRole {
        self.role
    }

    /// Provisioned peer slot selected by the adapter.
    pub const fn peer_id(self) -> u32 {
        self.peer_id
    }

    /// Number of peers in the configured profile.
    pub const fn max_peers(self) -> u32 {
        self.max_peers
    }
}

/// Endpoint metadata while the incarnation handshake is in progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemPendingInfo {
    device: IvshmemDeviceInfo,
    peer_id: u16,
    local_incarnation: NonZeroU32,
}

impl IvshmemPendingInfo {
    /// Configured device profile.
    pub const fn device(self) -> IvshmemDeviceInfo {
        self.device
    }

    /// Logical remote peer selected for this session.
    pub const fn peer_id(self) -> u16 {
        self.peer_id
    }

    /// Local incarnation published by this endpoint.
    pub const fn local_incarnation(self) -> NonZeroU32 {
        self.local_incarnation
    }
}

/// Endpoint metadata after both peers acknowledged the same incarnations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemEndpointInfo {
    device: IvshmemDeviceInfo,
    peer_id: u16,
    local_incarnation: NonZeroU32,
    peer_incarnation: NonZeroU32,
    observed_event: bool,
}

impl IvshmemEndpointInfo {
    /// Configured device profile.
    pub const fn device(self) -> IvshmemDeviceInfo {
        self.device
    }

    /// Logical remote peer selected by this session.
    pub const fn peer_id(self) -> u16 {
        self.peer_id
    }

    /// Local incarnation acknowledged by the peer.
    pub const fn local_incarnation(self) -> NonZeroU32 {
        self.local_incarnation
    }

    /// Peer incarnation acknowledged by this endpoint.
    pub const fn peer_incarnation(self) -> NonZeroU32 {
        self.peer_incarnation
    }

    /// Returns whether an event was observed during the handshake.
    pub const fn observed_event(self) -> bool {
        self.observed_event
    }
}

/// Message V1 endpoint carrying one in-progress incarnation handshake.
pub struct IvshmemPendingEndpoint<'a> {
    device: &'a IvshmemDevice,
    peer_id: u16,
    session: Option<IvshmemPortSession<'a>>,
    local_incarnation: NonZeroU32,
    observed_event: bool,
    peer_epoch: PeerEpoch,
    previous_state: Option<IvshmemSessionState>,
}

impl<'a> IvshmemPendingEndpoint<'a> {
    /// Returns the waiting-state metadata used by application diagnostics.
    pub const fn info(&self) -> IvshmemPendingInfo {
        IvshmemPendingInfo {
            device: self.device.info(),
            peer_id: self.peer_id,
            local_incarnation: self.local_incarnation,
        }
    }

    /// Polls the handshake, device events, and peer wakeups until both sides
    /// share a ready session or `timeout` expires.
    ///
    /// The call consumes the pending handshake. When `timeout` expires, the
    /// incarnation this side published is withdrawn and the lane is released, so
    /// a caller that retries after [`IvshmemDeviceError::SessionTimeout`] can open
    /// the same peer again instead of finding the lane closed for the rest of the
    /// device generation.
    pub fn wait_ready(
        mut self,
        timeout: Duration,
    ) -> Result<IvshmemEndpoint<'a>, IvshmemDeviceError> {
        let started = Instant::now();
        loop {
            if let Some(endpoint) = self.poll_ready_once()? {
                return Ok(endpoint);
            }
            if started.elapsed() >= timeout {
                return Err(IvshmemDeviceError::SessionTimeout);
            }
            thread::sleep(HANDSHAKE_POLL_DELAY);
        }
    }

    fn poll_ready_once(&mut self) -> Result<Option<IvshmemEndpoint<'a>>, IvshmemDeviceError> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let state = self.port_mut()?.poll_handshake()?;
        self.peer_epoch.observe(self.device, self.peer_id)?;
        match state {
            IvshmemSessionState::Ready { local, peer } => {
                if local != self.local_incarnation {
                    return Err(IvshmemDeviceError::IncarnationMismatch {
                        expected: self.local_incarnation,
                        actual: local,
                    });
                }
                let mut session = self
                    .session
                    .take()
                    .ok_or(IvshmemDeviceError::SessionReset)?;
                let endpoints = match session.port_mut().try_connect() {
                    Ok(endpoints) => endpoints,
                    Err(error) => {
                        // A failed connect created no Message V1 endpoint, so
                        // the pending session can withdraw the generation it
                        // published and release the lane before the connect
                        // failure reaches the caller.
                        let _ = session.release(self.device, self.peer_id);
                        drop(session);
                        return Err(error.into());
                    }
                };
                let (sender, receiver) = endpoints.into_parts();
                Ok(Some(IvshmemEndpoint::new(
                    self.device,
                    session,
                    sender,
                    receiver,
                    IvshmemEndpointInfo {
                        device: self.device.info(),
                        peer_id: self.peer_id,
                        local_incarnation: local,
                        peer_incarnation: peer,
                        observed_event: self.observed_event,
                    },
                    self.peer_epoch,
                )))
            }
            IvshmemSessionState::WaitingForPeer { .. }
            | IvshmemSessionState::WaitingForPeerAcknowledgement { .. } => {
                if self.previous_state != Some(state) {
                    self.device.ring_peer(self.peer_id)?;
                    self.previous_state = Some(state);
                }
                self.observed_event |= self.device.take_events(WAKE_EVENTS)? != 0;
                Ok(None)
            }
            // The backing was rebuilt or corrupted outside this session, so
            // this pending handshake can never complete.
            IvshmemSessionState::SessionLost { .. } => Err(IvshmemDeviceError::SessionLost),
            state => Err(IvshmemDeviceError::UnexpectedSessionState { state }),
        }
    }

    fn close_session(mut self) -> Result<(), IvshmemDeviceError> {
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        let released = session.release(self.device, self.peer_id);
        drop(session);
        released.map_err(IvshmemDeviceError::from)
    }

    fn port_mut(&mut self) -> Result<&mut IvshmemMessagePort<'a>, IvshmemDeviceError> {
        self.session
            .as_mut()
            .map(IvshmemPortSession::port_mut)
            .ok_or(IvshmemDeviceError::SessionReset)
    }
}

impl Drop for IvshmemPendingEndpoint<'_> {
    /// Releases the lane of a handshake that ends without connecting.
    ///
    /// A timeout, a lost session, or an abandoned session handle all reach this
    /// point: the pending handshake owns no Message V1 endpoint, so it only
    /// withdraws the incarnation it published, wakes the peer, and lets the
    /// lease free the lane. The next open on this lane therefore publishes the
    /// following incarnation instead of finding the lane closed for the rest of
    /// the device generation. A failing doorbell cannot be reported from `Drop`
    /// and does not keep the lane, because the peer re-reads the withdrawn
    /// header on its own poll.
    fn drop(&mut self) {
        if let Some(mut session) = self.session.take() {
            let _ = session.release(self.device, self.peer_id);
        }
    }
}

/// Connected logical Message V1 endpoint.
///
/// Dropping this endpoint ends its session like [`Self::close_session`] does:
/// the sender and receiver are released first, then the port withdraws the
/// generation it published and the lane becomes reopenable. The shared channel
/// stays readable for the peer, which keeps any published ACK.
pub struct IvshmemEndpoint<'a> {
    sender: Option<IvshmemMessageSender<'a>>,
    receiver: Option<IvshmemMessageReceiver<'a>>,
    session: IvshmemPortSession<'a>,
    device: &'a IvshmemDevice,
    peer_id: u16,
    info: IvshmemEndpointInfo,
    peer_epoch: PeerEpoch,
}

impl<'a> IvshmemEndpoint<'a> {
    const fn new(
        device: &'a IvshmemDevice,
        session: IvshmemPortSession<'a>,
        sender: IvshmemMessageSender<'a>,
        receiver: IvshmemMessageReceiver<'a>,
        info: IvshmemEndpointInfo,
        peer_epoch: PeerEpoch,
    ) -> Self {
        Self {
            sender: Some(sender),
            receiver: Some(receiver),
            session,
            device,
            peer_id: info.peer_id(),
            info,
            peer_epoch,
        }
    }

    /// Returns the ready-session metadata used by application diagnostics.
    pub const fn info(&self) -> IvshmemEndpointInfo {
        self.info
    }

    fn payload_session(&self) -> Result<IvshmemPayloadSession<'a>, IvshmemPayloadError> {
        self.session.port().open_payload_session()
    }

    fn wake_peer(&self) -> Result<(), IvshmemDeviceError> {
        self.device.ring_peer(self.peer_id)?;
        Ok(())
    }

    fn observe_event(&self) -> Result<bool, IvshmemDeviceError> {
        // The profile has one event vector. Treat it only as a wake hint:
        // callers check their own lane ring and epoch before waiting again, so
        // one session acknowledging the vector cannot consume another lane's
        // progress.
        Ok(self.device.take_events(WAKE_EVENTS)? != 0)
    }

    fn ensure_session_current(&mut self) -> Result<(), IvshmemDeviceError> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        if !self.session.port().is_session_current() {
            return Err(IvshmemDeviceError::SessionReset);
        }
        self.peer_epoch.observe(self.device, self.peer_id)
    }

    fn wait_for_shared_progress(
        &mut self,
        maximum_delay: Duration,
    ) -> Result<bool, IvshmemDeviceError> {
        self.ensure_session_current()?;
        let observed = self.observe_event()?;
        if !maximum_delay.is_zero() {
            thread::sleep(cmp::min(maximum_delay, RECORD_POLL_DELAY));
        }
        self.ensure_session_current()?;
        Ok(observed)
    }

    fn try_send_complete(&mut self, input: &[u8]) -> Result<bool, IvshmemError> {
        self.ensure_session_current().map_err(map_device_error)?;
        let sender = self.sender.as_mut().ok_or(IvshmemError::SessionReset)?;
        // The compile-time limit above keeps every unified message within one
        // slot. Checking capacity before start_message means a timeout cannot
        // leave a partial logical record behind for the next send.
        if sender.available_slots() == 0 {
            return Ok(false);
        }

        if let Err(error) = sender.start_message(input.len() as u64) {
            let _ = sender.try_abort();
            return Err(map_message_error(error));
        }
        let progress = match sender.try_write(input) {
            Ok(progress) => progress,
            Err(IvshmemMessageTransferError::SlotFull) => {
                let _ = sender.try_abort();
                return Ok(false);
            }
            Err(error) => {
                let _ = sender.try_abort();
                return Err(map_message_error(error));
            }
        };
        if !progress.is_complete() || progress.consumed() != input.len() {
            let _ = sender.try_abort();
            return Err(IvshmemError::SessionReset);
        }
        self.wake_peer().map_err(map_device_error)?;
        Ok(true)
    }

    fn try_receive_complete(&mut self, output: &mut [u8]) -> Result<Option<usize>, IvshmemError> {
        self.ensure_session_current().map_err(map_device_error)?;
        let Some(message_len) = self
            .receiver
            .as_mut()
            .ok_or(IvshmemError::SessionReset)?
            .peek_message_meta()
            .map_err(map_message_error)?
            .map(|meta| meta.len())
        else {
            return Ok(None);
        };
        if message_len > IVSHMEM_MAX_RECORD_BYTES as u64 {
            return Err(IvshmemError::MessageTooLarge { len: message_len });
        }
        if message_len == 0 {
            return Err(IvshmemError::InvalidMessageLength { len: 0 });
        }
        let message_len = usize::try_from(message_len)
            .map_err(|_| IvshmemError::MessageTooLarge { len: message_len })?;
        if message_len > output.len() {
            return Err(IvshmemError::BufferTooSmall {
                required: message_len,
                available: output.len(),
            });
        }

        let progress = self
            .receiver
            .as_mut()
            .ok_or(IvshmemError::SessionReset)?
            .try_read(&mut output[..message_len])
            .map_err(map_message_error)?;
        if !progress.is_complete() || progress.written() != message_len {
            return Err(IvshmemError::SessionReset);
        }

        if progress.consumed_slots() > 0
            && matches!(
                self.peer_epoch.is_current(self.device, self.peer_id),
                Ok(true)
            )
            && let Err(wake_error) = self.wake_peer()
            && matches!(
                self.peer_epoch.is_current(self.device, self.peer_id),
                Ok(true)
            )
        {
            return Err(map_device_error(wake_error));
        }
        Ok(Some(message_len))
    }

    fn close_session(mut self) -> Result<(), IvshmemDeviceError> {
        self.sender = None;
        self.receiver = None;
        // The endpoints above are gone, so this is the withdrawal point. The
        // lane itself is freed when `self` drops at the end of this call.
        self.session
            .release(self.device, self.peer_id)
            .map_err(IvshmemDeviceError::from)
    }
}

impl Drop for IvshmemEndpoint<'_> {
    /// Ends the session of an endpoint handle that is dropped without closing.
    ///
    /// The order matches [`Self::close_session`]: the local sender and receiver
    /// leave first, then the port withdraws the generation it published and the
    /// peer is woken, and only then does the lease free the lane. A caller that
    /// never closes its handle therefore cannot leave the lane unusable for the
    /// rest of the device generation, and a failing doorbell stays unreported
    /// because `Drop` has no caller to report it to.
    fn drop(&mut self) {
        self.sender = None;
        self.receiver = None;
        let _ = self.session.release(self.device, self.peer_id);
    }
}

impl MessageRecordEndpoint for IvshmemEndpoint<'_> {
    type Error = IvshmemDeviceError;

    fn start_record(&mut self, record_len: u64) -> Result<(), Self::Error> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        self.sender
            .as_mut()
            .ok_or(IvshmemDeviceError::SessionReset)?
            .start_message(record_len)?;
        Ok(())
    }

    fn write_record(&mut self, input: &[u8]) -> Result<RecordProgress, Self::Error> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let progress = self
            .sender
            .as_mut()
            .ok_or(IvshmemDeviceError::SessionReset)?
            .try_write(input)?;
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let progressed = progress.published_slots() > 0;
        if progressed {
            self.wake_peer()?;
        }
        Ok(RecordProgress::new(
            progress.consumed(),
            progressed,
            progress.is_complete(),
        ))
    }

    fn peek_record_len(&mut self) -> Result<Option<u64>, Self::Error> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let record_len = self
            .receiver
            .as_mut()
            .ok_or(IvshmemDeviceError::SessionReset)?
            .peek_message_meta()?
            .map(|meta| meta.len());
        self.peer_epoch.observe(self.device, self.peer_id)?;
        Ok(record_len)
    }

    fn read_record(&mut self, output: &mut [u8]) -> Result<RecordProgress, Self::Error> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let progress = self
            .receiver
            .as_mut()
            .ok_or(IvshmemDeviceError::SessionReset)?
            .try_read(output)?;
        let progressed = progress.consumed_slots() > 0;
        // A successful read has already copied and released its slots. If the
        // peer stops after publishing that credit, the read linearizes before
        // the epoch change. Post-read epoch failure therefore skips only the
        // now-useless wakeup and does not invalidate the completed read.
        if progressed
            && matches!(
                self.peer_epoch.is_current(self.device, self.peer_id),
                Ok(true)
            )
            && let Err(wake_error) = self.wake_peer()
            && matches!(
                self.peer_epoch.is_current(self.device, self.peer_id),
                Ok(true)
            )
        {
            return Err(wake_error);
        }
        Ok(RecordProgress::new(
            progress.written(),
            progressed,
            progress.is_complete(),
        ))
    }

    fn outbound_drained(&mut self) -> Result<bool, Self::Error> {
        let sender = self
            .sender
            .as_ref()
            .ok_or(IvshmemDeviceError::SessionReset)?;
        // Compare against this transport's own ring capacity: an ivshmem lane
        // holds one slot fewer than the hypercall ring, so a fixed constant
        // would never report a fully drained outbound ring there.
        if sender.available_slots() == sender.capacity() {
            // Recovered credit is the delivery linearization point. A peer may
            // stop immediately after its final read, so this evidence outranks
            // a later epoch change.
            return Ok(true);
        }
        self.peer_epoch.observe(self.device, self.peer_id)?;
        if !self.session.port().is_session_current() {
            return Err(IvshmemMessageTransferError::SessionLost.into());
        }
        Ok(false)
    }

    fn wait_for_progress(&mut self) -> Result<bool, Self::Error> {
        let peer_id = self.peer_id;
        self.peer_epoch.observe(self.device, peer_id)?;
        if !self.session.port().is_session_current() {
            return Err(IvshmemMessageTransferError::SessionLost.into());
        }
        let observed = self.observe_event()?;
        thread::sleep(RECORD_POLL_DELAY);
        self.peer_epoch.observe(self.device, peer_id)?;
        Ok(observed)
    }
}

/// Opaque unified IVSHMEM session.
///
/// The session owns either the in-progress handshake or the connected Message
/// V1 endpoint. Methods requiring `&mut self` serialize all calls on the
/// session. The device must outlive the session; `ivshmem_close` consumes the
/// session by value.
pub struct IvshmemSession<'a> {
    state: SessionProgress<'a>,
    peer_id: u16,
    failed: bool,
}

enum SessionProgress<'a> {
    Pending(IvshmemPendingEndpoint<'a>),
    Ready(IvshmemEndpoint<'a>),
    Reset,
}

impl<'a> IvshmemSession<'a> {
    /// Returns the logical remote peer selected when this session was opened.
    pub const fn peer_id(&self) -> u16 {
        self.peer_id
    }

    fn ensure_ready(&mut self, deadline: OperationDeadline) -> Result<(), IvshmemError> {
        if self.failed {
            return Err(IvshmemError::SessionReset);
        }
        loop {
            let state = mem::replace(&mut self.state, SessionProgress::Reset);
            match state {
                SessionProgress::Reset => {
                    self.failed = true;
                    return Err(IvshmemError::SessionReset);
                }
                SessionProgress::Pending(mut pending) => match pending.poll_ready_once() {
                    Ok(None) => {
                        self.state = SessionProgress::Pending(pending);
                    }
                    Ok(Some(endpoint)) => {
                        self.state = SessionProgress::Ready(endpoint);
                        return Ok(());
                    }
                    Err(error) => {
                        let error = map_device_error(error);
                        let _ = pending.close_session();
                        self.failed = true;
                        self.state = SessionProgress::Reset;
                        return Err(error);
                    }
                },
                SessionProgress::Ready(mut endpoint) => {
                    let current = endpoint.ensure_session_current();
                    self.state = SessionProgress::Ready(endpoint);
                    match current {
                        Ok(()) => return Ok(()),
                        Err(error) if is_session_reset(&error) => {
                            self.failed = true;
                            return Err(IvshmemError::SessionReset);
                        }
                        Err(error) => return Err(IvshmemError::Device(error)),
                    }
                }
            }

            let remaining = deadline.remaining();
            if remaining.is_zero() {
                return Err(IvshmemError::TimedOut);
            }
            thread::sleep(cmp::min(remaining, HANDSHAKE_POLL_DELAY));
        }
    }

    fn endpoint_mut(&mut self) -> Result<&mut IvshmemEndpoint<'a>, IvshmemError> {
        if self.failed {
            return Err(IvshmemError::SessionReset);
        }
        match &mut self.state {
            SessionProgress::Ready(endpoint) => Ok(endpoint),
            SessionProgress::Pending(_) | SessionProgress::Reset => Err(IvshmemError::SessionReset),
        }
    }

    fn record_error(&mut self, error: IvshmemError) -> IvshmemError {
        if matches!(&error, IvshmemError::SessionReset) {
            self.failed = true;
        }
        error
    }

    fn close(self) -> Result<(), IvshmemError> {
        match self.state {
            SessionProgress::Pending(pending) => pending.close_session().map_err(map_device_error),
            SessionProgress::Ready(endpoint) => endpoint.close_session().map_err(map_device_error),
            SessionProgress::Reset => Ok(()),
        }
    }
}

/// Iterates the logical peer slots addressable from this guest.
///
/// The local slot is omitted. Slots without an attached peer remain listed
/// because a session may be opened before that peer starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IvshmemPeerList {
    local_peer_id: u16,
    max_peers: u16,
    next_peer_id: u16,
}

impl Iterator for IvshmemPeerList {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        while self.next_peer_id < self.max_peers {
            let peer_id = self.next_peer_id;
            self.next_peer_id += 1;
            if peer_id != self.local_peer_id {
                return Some(peer_id);
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = usize::from(self.max_peers.saturating_sub(self.next_peer_id));
        let local_remaining = usize::from(
            self.local_peer_id >= self.next_peer_id && self.local_peer_id < self.max_peers,
        );
        let len = remaining.saturating_sub(local_remaining);
        (len, Some(len))
    }
}

impl ExactSizeIterator for IvshmemPeerList {}

/// Lists logical peer slots excluding this guest's own slot.
///
/// The result is allocation-free and may be iterated without exposing PCI
/// identities or device discovery details.
pub fn ivshmem_list_peers(device: &IvshmemDevice) -> IvshmemPeerList {
    IvshmemPeerList {
        local_peer_id: device.local_peer_id(),
        max_peers: device.device.max_peers() as u16,
        next_peer_id: 0,
    }
}

/// Opens the pair profile's unified message session without waiting for the
/// peer.
///
/// The returned pending session completes its handshake during the first
/// `ivshmem_send` or `ivshmem_recv` call. A zero timeout performs one nonblocking
/// progress attempt; a positive timeout is bounded and preserves the pending
/// handshake when it expires.
///
/// Message-lane profiles have more than one addressable peer and return
/// [`IvshmemError::PeerRequired`]; use [`ivshmem_open_peer`] on those profiles.
pub fn ivshmem_open(device: &IvshmemDevice) -> Result<IvshmemSession<'_>, IvshmemError> {
    let pending = device.open_endpoint().map_err(map_device_error)?;
    let peer_id = pending.info().peer_id();
    Ok(IvshmemSession {
        state: SessionProgress::Pending(pending),
        peer_id,
        failed: false,
    })
}

/// Opens one logical peer lane without waiting for that peer.
///
/// Different remote peers may have concurrent sessions borrowed from the same
/// `IvshmemDevice`. Opening a second session for the same lane returns
/// [`IvshmemError::SessionAlreadyOpen`]. Unknown and local peer IDs are rejected.
pub fn ivshmem_open_peer(
    device: &IvshmemDevice,
    peer_id: u16,
) -> Result<IvshmemSession<'_>, IvshmemError> {
    let pending = device
        .open_peer_endpoint(peer_id)
        .map_err(map_device_error)?;
    Ok(IvshmemSession {
        state: SessionProgress::Pending(pending),
        peer_id,
        failed: false,
    })
}

/// Sends one complete 1..=48-byte message.
///
/// `timeout_ms` includes handshake and outbound ring-capacity waits. The call
/// never leaves a partial record active after returning `TimedOut`.
pub fn ivshmem_send(
    session: &mut IvshmemSession<'_>,
    message: &[u8],
    timeout_ms: i32,
) -> Result<(), IvshmemError> {
    if message.is_empty() {
        return Err(IvshmemError::InvalidArgument {
            argument: "empty outgoing message",
        });
    }
    if message.len() > IVSHMEM_MAX_RECORD_BYTES {
        return Err(IvshmemError::MessageTooLarge {
            len: message.len() as u64,
        });
    }
    let deadline = OperationDeadline::new(timeout_ms)?;
    session.ensure_ready(deadline)?;

    loop {
        let outcome = session.endpoint_mut()?.try_send_complete(message);
        match outcome {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return Err(session.record_error(error)),
        }
        if deadline.remaining().is_zero() {
            return Err(IvshmemError::TimedOut);
        }
        let wait = session.endpoint_mut()?.wait_for_progress();
        if let Err(error) = wait {
            return Err(session.record_error(map_device_error(error)));
        }
    }
}

/// Receives one complete 1..=48-byte message.
///
/// The buffer may be larger than 48 bytes. An oversized inbound record or a
/// record that does not fit the buffer is left at the receive head.
pub fn ivshmem_recv(
    session: &mut IvshmemSession<'_>,
    output: &mut [u8],
    timeout_ms: i32,
) -> Result<usize, IvshmemError> {
    if output.is_empty() {
        return Err(IvshmemError::InvalidArgument {
            argument: "empty receive buffer",
        });
    }
    let deadline = OperationDeadline::new(timeout_ms)?;
    session.ensure_ready(deadline)?;

    loop {
        let outcome = session.endpoint_mut()?.try_receive_complete(output);
        match outcome {
            Ok(Some(message_len)) => return Ok(message_len),
            Ok(None) if deadline.remaining().is_zero() => return Err(IvshmemError::TimedOut),
            Ok(None) => {
                let wait = session.endpoint_mut()?.wait_for_progress();
                if let Err(error) = wait {
                    return Err(session.record_error(map_device_error(error)));
                }
            }
            Err(error) => return Err(session.record_error(error)),
        }
    }
}

/// Publishes one descriptor-backed payload through the session's local lane.
///
/// The operation waits for sender credit before reserving the payload, fills
/// the checked local shared window from `input`, commits the descriptor, and
/// rings the peer doorbell. It returns after the descriptor is published; it
/// does not wait for the peer acknowledgement in the same call. The next write
/// observes credit again before publishing.
///
/// `timeout_ms == 0` performs one nonblocking attempt. Positive values are
/// bounded by [`IVSHMEM_MAX_TIMEOUT_MS`] and include handshake and credit polling,
/// but not the payload copy itself.
///
/// The copy runs through `IvshmemPayloadWriter::write_bytes`, so this entry
/// point never builds a Rust reference over memory the peer may read: the
/// bytes are written with volatile stores inside the descriptor this writer
/// reserved.
///
/// If `commit` succeeds but the doorbell or post-commit session validation
/// fails, the descriptor is already visible to a polling peer while this
/// function reports the error.
pub fn ivshmem_write_shared(
    session: &mut IvshmemSession<'_>,
    offset: u32,
    len: u32,
    timeout_ms: i32,
    input: &[u8],
) -> Result<(), IvshmemError> {
    if len == 0 {
        return Err(IvshmemError::InvalidArgument {
            argument: "shared payload length must be nonzero",
        });
    }
    let Ok(expected) = usize::try_from(len) else {
        return Err(IvshmemError::InvalidArgument {
            argument: "shared payload length overflows usize",
        });
    };
    if input.len() != expected {
        return Err(IvshmemError::InvalidArgument {
            argument: "shared payload length does not match the provided bytes",
        });
    }
    let deadline = OperationDeadline::new(timeout_ms)?;
    session.ensure_ready(deadline)?;

    let payload = match session.endpoint_mut() {
        Ok(endpoint) => endpoint.payload_session().map_err(map_payload_error),
        Err(error) => Err(error),
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(error) => return Err(session.record_error(error)),
    };
    validate_shared_range(offset, len, payload.available_len())?;

    let mut polls = 0;
    loop {
        if polls >= SHARED_POLL_BUDGET {
            return Err(IvshmemError::TimedOut);
        }
        polls += 1;

        if shared_send_credit(session, payload)? {
            break;
        }
        if deadline.remaining().is_zero() {
            return Err(IvshmemError::TimedOut);
        }
        shared_wait(session, deadline)?;
    }

    let commit = match session.endpoint_mut() {
        Ok(endpoint) => match endpoint.ensure_session_current() {
            Ok(()) => match payload.publish_payload(endpoint.session.port_mut(), offset, len) {
                Ok(mut writer) => match writer.write_bytes(0, input) {
                    Ok(()) => writer.commit().map_err(map_payload_error),
                    Err(error) => Err(map_payload_error(error)),
                },
                Err(error) => Err(map_payload_error(error)),
            },
            Err(error) => Err(map_device_error(error)),
        },
        Err(error) => Err(error),
    };
    if let Err(error) = commit {
        return Err(session.record_error(error));
    }

    shared_notify(session)
}

/// Receives one descriptor-backed payload and consumes it before release.
///
/// The peer payload window is polled until one descriptor is available. The
/// checked read-only window is copied into `output`; only after the copy does
/// the function acknowledge the descriptor and ring the peer doorbell.
///
/// `timeout_ms == 0` performs one nonblocking attempt. Positive values are
/// bounded by [`IVSHMEM_MAX_TIMEOUT_MS`] and use a fixed poll budget in addition to
/// the deadline. The copy itself is not included in the timeout.
///
/// An `output` smaller than the published descriptor returns
/// [`IvshmemError::BufferTooSmall`] without acknowledging it, so the caller can
/// retry with a larger buffer. The copy runs through
/// `IvshmemPayloadView::read_bytes`, so this entry point never builds a Rust
/// reference over memory the peer may still rewrite.
pub fn ivshmem_read_shared(
    session: &mut IvshmemSession<'_>,
    output: &mut [u8],
    timeout_ms: i32,
) -> Result<usize, IvshmemError> {
    let deadline = OperationDeadline::new(timeout_ms)?;
    session.ensure_ready(deadline)?;

    let payload = match session.endpoint_mut() {
        Ok(endpoint) => endpoint.payload_session().map_err(map_payload_error),
        Err(error) => Err(error),
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(error) => return Err(session.record_error(error)),
    };

    let mut polls = 0;
    let view = loop {
        if polls >= SHARED_POLL_BUDGET {
            return Err(IvshmemError::TimedOut);
        }
        polls += 1;

        if let Some(view) = shared_poll(session, payload)? {
            break view;
        }
        if deadline.remaining().is_zero() {
            return Err(IvshmemError::TimedOut);
        }
        shared_wait(session, deadline)?;
    };

    let len = view.len();
    if len > output.len() {
        return Err(IvshmemError::BufferTooSmall {
            required: len,
            available: output.len(),
        });
    }
    if let Err(error) = view.read_bytes(0, &mut output[..len]) {
        return Err(session.record_error(map_payload_error(error)));
    }

    let released = match session.endpoint_mut() {
        Ok(endpoint) => match endpoint.ensure_session_current() {
            Ok(()) => match payload.release_payload(endpoint.session.port_mut(), view) {
                Ok(()) => endpoint.ensure_session_current().map_err(map_device_error),
                Err(error) => Err(map_payload_error(error)),
            },
            Err(error) => Err(map_device_error(error)),
        },
        Err(error) => Err(error),
    };
    if let Err(error) = released {
        return Err(session.record_error(error));
    }

    shared_notify(session)?;
    Ok(len)
}

/// Closes and consumes one unified IVSHMEM session.
///
/// Safe Rust makes a null or reused handle unrepresentable. The consumed
/// endpoint invalidates the shared session and releases the device slot for a
/// later open: the peer observes a changed incarnation and must reopen its own
/// session. A doorbell failure is reported after the handle is consumed and does
/// not keep the lane, because the peer re-reads the withdrawn header.
pub fn ivshmem_close(session: IvshmemSession<'_>) -> Result<(), IvshmemError> {
    session.close()
}

fn validate_shared_range(offset: u32, len: u32, available: usize) -> Result<(), IvshmemError> {
    let end = u64::from(offset) + u64::from(len);
    let end = usize::try_from(end).map_err(|_| IvshmemError::InvalidArgument {
        argument: "shared payload range overflows usize",
    })?;
    if len == 0 || end > available {
        return Err(IvshmemError::InvalidArgument {
            argument: "shared payload range is empty or outside the payload window",
        });
    }
    Ok(())
}

fn shared_send_credit<'a>(
    session: &mut IvshmemSession<'a>,
    payload: IvshmemPayloadSession<'a>,
) -> Result<bool, IvshmemError> {
    let result = match session.endpoint_mut() {
        Ok(endpoint) => match endpoint.ensure_session_current() {
            Ok(()) => payload
                .has_send_credit(endpoint.session.port_mut())
                .map_err(map_payload_error),
            Err(error) => Err(map_device_error(error)),
        },
        Err(error) => Err(error),
    };
    result.map_err(|error| session.record_error(error))
}

fn shared_poll<'a>(
    session: &mut IvshmemSession<'a>,
    payload: IvshmemPayloadSession<'a>,
) -> Result<Option<IvshmemPayloadView<'a>>, IvshmemError> {
    let result = match session.endpoint_mut() {
        Ok(endpoint) => match endpoint.ensure_session_current() {
            Ok(()) => match payload.poll_payload(endpoint.session.port_mut()) {
                Ok(view) => endpoint
                    .ensure_session_current()
                    .map(|()| view)
                    .map_err(map_device_error),
                Err(error) => Err(map_payload_error(error)),
            },
            Err(error) => Err(map_device_error(error)),
        },
        Err(error) => Err(error),
    };
    result.map_err(|error| session.record_error(error))
}

fn shared_wait(
    session: &mut IvshmemSession<'_>,
    deadline: OperationDeadline,
) -> Result<(), IvshmemError> {
    let result = match session.endpoint_mut() {
        Ok(endpoint) => endpoint
            .wait_for_shared_progress(deadline.remaining())
            .map_err(map_device_error),
        Err(error) => Err(error),
    };
    result
        .map(|_| ())
        .map_err(|error| session.record_error(error))
}

fn shared_notify(session: &mut IvshmemSession<'_>) -> Result<(), IvshmemError> {
    let result = match session.endpoint_mut() {
        Ok(endpoint) => match endpoint.wake_peer() {
            Ok(()) => endpoint.ensure_session_current().map_err(map_device_error),
            Err(error) => Err(map_device_error(error)),
        },
        Err(error) => Err(error),
    };
    result.map_err(|error| session.record_error(error))
}

#[derive(Clone, Copy)]
struct OperationDeadline {
    end: Instant,
}

impl OperationDeadline {
    fn new(timeout_ms: i32) -> Result<Self, IvshmemError> {
        if !(0..=IVSHMEM_MAX_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(IvshmemError::InvalidArgument {
                argument: "timeout outside 0..=60000 ms",
            });
        }
        Ok(Self {
            end: Instant::now() + Duration::from_millis(timeout_ms as u64),
        })
    }

    fn remaining(self) -> Duration {
        // ArceOS `Instant::duration_since` saturates to zero for future instants.
        self.end.duration_since(Instant::now())
    }
}

/// Errors reported by the configured ArceOS IVSHMEM device adapter.
#[derive(Debug, Error)]
pub enum IvshmemDeviceError {
    /// PCI discovery or BAR access failed.
    #[error("ivshmem device error: {0}")]
    Device(#[from] IvshmemPciError),
    /// Message V1 attach, handshake, or connection failed.
    #[error("ivshmem message error: {0}")]
    MessagePort(#[from] IvshmemMessageError),
    /// Logical Message V1 send or receive failed.
    #[error("IVSHMEM message error: {0}")]
    Message(#[from] IvshmemMessageTransferError),
    /// The configured role does not match the guest peer slot.
    #[error("IVSHMEM role {role:?} expects peer {expected}, guest is peer {actual}")]
    RoleMismatch {
        /// Configured asymmetric role.
        role: IvshmemPeerRole,
        /// Peer slot selected by the role.
        expected: u32,
        /// Peer slot advertised by the device.
        actual: u32,
    },
    /// The device profile has an unexpected peer count.
    #[error("ivshmem profile has {actual} peers, expected {expected}")]
    UnexpectedPeerCount {
        /// Required peer count.
        expected: u32,
        /// Advertised peer count.
        actual: u32,
    },
    /// The advertised profile cannot provide unified Message V1 sessions.
    #[error("unsupported IVSHMEM profile: max_peers={max_peers}, message_lanes={message_lanes}")]
    UnsupportedProfile {
        /// Advertised peer count.
        max_peers: u32,
        /// Whether per-target message lanes are enabled.
        message_lanes: bool,
    },
    /// A requested logical peer is local or outside the advertised profile.
    #[error(
        "IVSHMEM peer {peer_id} is invalid for local peer {local_peer_id} in a {max_peers}-peer \
         profile"
    )]
    InvalidPeer {
        /// Requested logical peer.
        peer_id: u16,
        /// This guest's logical peer.
        local_peer_id: u16,
        /// Number of peers in the profile.
        max_peers: u16,
    },
    /// A multi-peer profile requires an explicit target peer.
    #[error("IVSHMEM profile with {max_peers} peers requires a peer id")]
    PeerRequired {
        /// Number of peers in the profile.
        max_peers: u32,
    },
    /// The selected logical lane already has an endpoint.
    #[error("the selected ivshmem peer lane is already open")]
    SessionAlreadyOpen,
    /// The selected lane cannot start another session.
    ///
    /// Kept part of the public error surface for existing consumers. A lane that
    /// ended its session is no longer reported this way: dropping or closing the
    /// endpoint withdraws its generation and releases the lane, so the next open
    /// publishes the following incarnation.
    #[error("the selected ivshmem peer lane is closed")]
    SessionClosed,
    /// The shared Message V1 incarnation no longer belongs to this endpoint.
    #[error("the configured ivshmem endpoint session was reset")]
    SessionReset,
    /// The peer epoch changed or the shared ring cursors left the single
    /// capacity window, so this session generation is unrecoverable.
    #[error("the configured ivshmem endpoint session was lost")]
    SessionLost,
    /// The peer did not join before the session timeout.
    #[error("peer did not join the ivshmem Message V1 session")]
    SessionTimeout,
    /// Handshake left the waiting path.
    #[error("ivshmem Message V1 handshake is not ready: {state:?}")]
    UnexpectedSessionState {
        /// Observed session state.
        state: IvshmemSessionState,
    },
    /// Ready state disagreed with the local incarnation.
    #[error("ivshmem session incarnation is {actual}, expected {expected}")]
    IncarnationMismatch {
        /// Local incarnation created by this endpoint.
        expected: NonZeroU32,
        /// Incarnation reported ready.
        actual: NonZeroU32,
    },
    /// The host reset/detach epoch changed after the first peer attach.
    #[error("peer reset epoch changed from {expected} to {observed}")]
    PeerEpochChanged {
        /// First stable nonzero epoch observed for the peer.
        expected: u64,
        /// Later observed peer epoch.
        observed: u64,
    },
}

/// Typed failures from the unified IVSHMEM message interface.
#[derive(Debug, Error)]
pub enum IvshmemError {
    /// An argument violates the IVSHMEM message contract (C `EINVAL`).
    #[error("invalid IVSHMEM argument: {argument}")]
    InvalidArgument {
        /// Rejected argument.
        argument: &'static str,
    },
    /// A record exceeds the unified message limit (C `EMSGSIZE`).
    #[error("IVSHMEM message length {len} exceeds {IVSHMEM_MAX_RECORD_BYTES} bytes")]
    MessageTooLarge {
        /// Declared or supplied record length.
        len: u64,
    },
    /// An inbound record does not fit the caller's receive buffer (C `ENOSPC`).
    #[error("IVSHMEM receive buffer has {available} bytes but the record requires {required}")]
    BufferTooSmall {
        /// Number of bytes required by the next record.
        required: usize,
        /// Number of writable bytes supplied by the caller.
        available: usize,
    },
    /// The next inbound record is empty, outside the 1..=48-byte contract.
    #[error("invalid IVSHMEM message length {len}")]
    InvalidMessageLength {
        /// Declared complete-message length.
        len: u64,
    },
    /// The peer or ring capacity was unavailable before timeout (C `EAGAIN`).
    #[error("IVSHMEM operation timed out")]
    TimedOut,
    /// The session incarnation changed and must be closed before reopening
    /// (C `EPIPE`).
    #[error("IVSHMEM session was reset")]
    SessionReset,
    /// The selected peer lane already owns an open session (C `EBUSY`).
    #[error("the selected IVSHMEM peer lane is already open")]
    SessionAlreadyOpen,
    /// A multi-peer profile needs an explicit peer selection (C
    /// `EDESTADDRREQ`).
    #[error("IVSHMEM profile with {max_peers} peers requires a peer id")]
    PeerRequired {
        /// Number of peers in the profile.
        max_peers: u32,
    },
    /// The advertised device profile has no unified IVSHMEM implementation (C
    /// `EOPNOTSUPP`).
    #[error("unsupported IVSHMEM profile with {max_peers} peers")]
    UnsupportedProfile {
        /// Number of peers in the profile.
        max_peers: u32,
    },
    /// The peer or lane did not negotiate shared payload descriptors (C
    /// `EOPNOTSUPP`).
    #[error("shared payload descriptors are not supported by this peer or lane")]
    SharedPayloadUnsupported,
    /// Negotiated shared-payload framing or session state failed.
    #[error(transparent)]
    SharedPayload(#[from] IvshmemPayloadError),
    /// Device discovery, BAR access, or doorbell operation failed.
    #[error(transparent)]
    Device(#[from] IvshmemDeviceError),
    /// Message V1 framing or transport state failed.
    #[error(transparent)]
    Message(#[from] IvshmemMessageTransferError),
}

fn is_session_reset(error: &IvshmemDeviceError) -> bool {
    matches!(
        error,
        IvshmemDeviceError::SessionClosed
            | IvshmemDeviceError::SessionReset
            | IvshmemDeviceError::SessionLost
            | IvshmemDeviceError::PeerEpochChanged { .. }
            | IvshmemDeviceError::Message(
                IvshmemMessageTransferError::SessionLost
                    | IvshmemMessageTransferError::CursorOutOfRange { .. }
            )
    )
}

fn map_device_error(error: IvshmemDeviceError) -> IvshmemError {
    if is_session_reset(&error) {
        IvshmemError::SessionReset
    } else {
        match error {
            IvshmemDeviceError::SessionAlreadyOpen => IvshmemError::SessionAlreadyOpen,
            IvshmemDeviceError::SessionTimeout => IvshmemError::TimedOut,
            IvshmemDeviceError::PeerRequired { max_peers } => {
                IvshmemError::PeerRequired { max_peers }
            }
            IvshmemDeviceError::UnsupportedProfile { max_peers, .. } => {
                IvshmemError::UnsupportedProfile { max_peers }
            }
            IvshmemDeviceError::InvalidPeer { .. } => IvshmemError::InvalidArgument {
                argument: "peer id is local or outside the advertised profile",
            },
            error => IvshmemError::Device(error),
        }
    }
}

fn map_message_error(error: IvshmemMessageTransferError) -> IvshmemError {
    match error {
        IvshmemMessageTransferError::SessionLost
        | IvshmemMessageTransferError::CursorOutOfRange { .. } => IvshmemError::SessionReset,
        error => IvshmemError::Message(error),
    }
}

fn map_payload_error(error: IvshmemPayloadError) -> IvshmemError {
    match error {
        IvshmemPayloadError::FeatureNotNegotiated | IvshmemPayloadError::WindowTooSmall { .. } => {
            IvshmemError::SharedPayloadUnsupported
        }
        IvshmemPayloadError::SessionChanged | IvshmemPayloadError::NotReady { .. } => {
            IvshmemError::SessionReset
        }
        IvshmemPayloadError::Message(IvshmemMessageError::SessionNotReady { .. }) => {
            IvshmemError::SessionReset
        }
        error => IvshmemError::SharedPayload(error),
    }
}
