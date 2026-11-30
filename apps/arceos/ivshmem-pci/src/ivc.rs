use core::{cell::Cell, cmp, mem, num::NonZeroU32};

use ax_std::{
    thread,
    time::{Duration, Instant},
};
use axivc::{
    IVC_DEFAULT_FALLBACK_POLL_ROUNDS, IVC_RING_CAPACITY, IVSHMEM_LANE_MAX_PEERS,
    IVSHMEM_LANE_PAYLOAD_OFFSET, IvcMessageError, IvcMessageReceiver, IvcMessageSender,
    IvshmemFeatures, IvshmemMessageError, IvshmemMessagePort, IvshmemPayloadError,
    IvshmemPayloadSession, IvshmemPayloadView, IvshmemSessionState,
};
use thiserror::Error;

use crate::{
    EVENT_VECTOR_0, IvshmemDevice, IvshmemError, IvshmemLayout,
    record::{MessageRecordEndpoint, RecordProgress},
};

const EXPECTED_MAX_PEERS: u32 = 2;
const MAX_PROFILE_PEERS: usize = IVSHMEM_LANE_MAX_PEERS as usize;
const PUBLISHER_PEER_ID: u32 = 0;
const SUBSCRIBER_PEER_ID: u32 = 1;
const DOORBELL_VECTOR: u16 = 0;
const HANDSHAKE_POLL_DELAY: Duration = Duration::from_millis(1);
const RECORD_POLL_DELAY: Duration = Duration::from_millis(1);
const SHARED_POLL_BUDGET: usize = IVC_DEFAULT_FALLBACK_POLL_ROUNDS;
const _: () = assert!(SHARED_POLL_BUDGET >= IVC_MAX_TIMEOUT_MS as usize);

/// Maximum payload carried by one unified IVC message.
pub const IVC_MAX_RECORD_BYTES: usize = 48;
/// Maximum accepted timeout for a unified IVC operation.
pub const IVC_MAX_TIMEOUT_MS: i32 = 60_000;

const _: () = assert!(IVC_MAX_RECORD_BYTES <= axivc::IVC_SLOT_FRAGMENT_CAPACITY);

/// Legacy two-peer diagnostic role.
///
/// The unified message API derives this value from discovery. The explicit
/// constructor remains available for the controlled publisher/subscriber
/// fragment regression. Multi-peer sessions select their destination by peer
/// id and do not use this role for routing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IvcPeerRole {
    /// Request producer at peer slot zero.
    Publisher,
    /// Request consumer and response producer at peer slot one.
    Subscriber,
}

impl IvcPeerRole {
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

/// Ownership state of one logical peer lane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionState {
    Unused,
    Active,
    Published,
    Closed,
}

/// Releases one logical peer lane without invalidating shared state.
///
/// A published session becomes permanently closed when its owner drops. The
/// shared channel remains readable so the peer can consume the last published
/// ACK; a later device generation is detected through the host reset epoch.
struct SessionLease<'a> {
    state: &'a Cell<SessionState>,
}

impl<'a> SessionLease<'a> {
    fn acquire(state: &'a Cell<SessionState>) -> Result<Self, IvcDeviceError> {
        match state.get() {
            SessionState::Unused => {
                state.set(SessionState::Active);
                Ok(Self { state })
            }
            SessionState::Active | SessionState::Published => {
                Err(IvcDeviceError::SessionAlreadyOpen)
            }
            SessionState::Closed => Err(IvcDeviceError::SessionClosed),
        }
    }

    fn mark_published(&self) {
        self.state.set(SessionState::Published);
    }

    fn mark_reusable(&self) {
        self.state.set(SessionState::Unused);
    }
}

impl Drop for SessionLease<'_> {
    fn drop(&mut self) {
        self.state.set(match self.state.get() {
            SessionState::Unused => SessionState::Unused,
            SessionState::Active => SessionState::Unused,
            SessionState::Published | SessionState::Closed => SessionState::Closed,
        });
    }
}

/// Message V1 port plus the device-session ownership lease.
struct IvcPortSession<'a> {
    port: IvshmemMessagePort<'a>,
    _lease: SessionLease<'a>,
}

impl<'a> IvcPortSession<'a> {
    const fn new(port: IvshmemMessagePort<'a>, lease: SessionLease<'a>) -> Self {
        Self {
            port,
            _lease: lease,
        }
    }

    fn port(&self) -> &IvshmemMessagePort<'a> {
        &self.port
    }

    fn port_mut(&mut self) -> &mut IvshmemMessagePort<'a> {
        &mut self.port
    }
}

/// Observes the host-owned peer epoch while tolerating a peer that has not
/// attached yet.
#[derive(Clone, Copy, Default)]
struct PeerEpoch {
    baseline: Option<u64>,
}

impl PeerEpoch {
    fn observe(&mut self, device: &IvcDevice, peer_id: u16) -> Result<(), IvcDeviceError> {
        let observed = device.peer_epoch(peer_id)?;
        // The hardware contract reserves zero for an epoch that has not been
        // published yet, so a late peer may attach after this endpoint. Keep
        // waiting for the first stable nonzero value instead of treating zero
        // as a generation change.
        if observed == 0 {
            return Ok(());
        }
        match self.baseline {
            Some(expected) if observed != expected => {
                Err(IvcDeviceError::PeerEpochChanged { expected, observed })
            }
            Some(_) => Ok(()),
            None => {
                self.baseline = Some(observed);
                Ok(())
            }
        }
    }

    fn is_current(&self, device: &IvcDevice, peer_id: u16) -> Result<bool, IvcDeviceError> {
        let observed = device.peer_epoch(peer_id)?;
        Ok(match self.baseline {
            Some(expected) => observed == 0 || observed == expected,
            None => true,
        })
    }
}

/// Configured ArceOS IVC device.
///
/// Each remote logical peer has an independent ownership cell. Multiple
/// immutable borrows of this device may create sessions for different peers,
/// while a second session for the same peer is rejected. `Cell` deliberately
/// keeps the device local to one execution context; this does not make IVC
/// handles shareable across threads.
pub struct IvcDevice {
    device: IvshmemDevice,
    role: IvcPeerRole,
    lanes: [Cell<SessionState>; MAX_PROFILE_PEERS],
}

impl IvcDevice {
    /// Discovers the ivshmem endpoint and derives a supported pair or
    /// message-lane profile from its AXIV capability.
    pub fn discover() -> Result<Self, IvcDeviceError> {
        Ok(Self::from_device(IvshmemDevice::discover_auto()?))
    }

    /// Discovers the configured two-peer ivshmem endpoint for `role`.
    ///
    /// The adapter validates the hardware peer assignment, so applications do
    /// not select or interpret raw peer slots.
    pub fn open(role: IvcPeerRole) -> Result<Self, IvcDeviceError> {
        let device = Self::discover_two_peer()?;
        if device.peer_id() != role.peer_id() {
            return Err(IvcDeviceError::RoleMismatch {
                role,
                expected: role.peer_id(),
                actual: device.peer_id(),
            });
        }
        Ok(Self::from_device(device))
    }

    fn from_device(device: IvshmemDevice) -> Self {
        let role = IvcPeerRole::from_peer_id(device.peer_id());
        Self {
            device,
            role,
            lanes: core::array::from_fn(|_| Cell::new(SessionState::Unused)),
        }
    }

    fn discover_two_peer() -> Result<IvshmemDevice, IvcDeviceError> {
        let device = IvshmemDevice::discover(IvshmemLayout::two_peer())?;
        if device.max_peers() != EXPECTED_MAX_PEERS {
            return Err(IvcDeviceError::UnexpectedPeerCount {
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

    fn remote_peer_id(&self, peer_id: u16) -> Result<u32, IvcDeviceError> {
        let local_peer_id = self.local_peer_id();
        let max_peers = self.device.max_peers() as u16;
        if peer_id >= max_peers || peer_id == local_peer_id {
            return Err(IvcDeviceError::InvalidPeer {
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
    pub const fn info(&self) -> IvcDeviceInfo {
        IvcDeviceInfo {
            role: self.role,
            peer_id: self.device.peer_id(),
            max_peers: self.device.max_peers(),
        }
    }

    /// Creates the pair profile's Message V1 endpoint and publishes its
    /// incarnation.
    pub fn open_endpoint(&self) -> Result<IvcPendingEndpoint<'_>, IvcDeviceError> {
        if self.is_message_lane_profile() {
            return Err(IvcDeviceError::PeerRequired {
                max_peers: self.device.max_peers(),
            });
        }
        if !self.is_pair_profile() {
            return Err(IvcDeviceError::UnsupportedProfile {
                max_peers: self.device.max_peers(),
                message_lanes: self.device.uses_message_lanes(),
            });
        }
        self.open_peer_endpoint(self.pair_remote_peer_id())
    }

    /// Creates one logical peer lane while preserving the device's shared
    /// borrow.
    fn open_peer_endpoint(&self, peer_id: u16) -> Result<IvcPendingEndpoint<'_>, IvcDeviceError> {
        if !self.is_pair_profile() && !self.is_message_lane_profile() {
            return Err(IvcDeviceError::UnsupportedProfile {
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
        // SAFETY: `IvcDevice` owns the BAR2 mapping. The lease selects exactly
        // one target lane, the local view is writable and exclusively owned by
        // this guest, and the target view is consumed read-only. Lane ranges
        // are disjoint and both views stay alive for `'a`.
        let mut port = if requested_features.is_empty() {
            // SAFETY: same mapping and ownership contract as the feature-aware
            // attach below; this path requests no optional capability.
            unsafe {
                IvshmemMessagePort::attach(
                    local_output.as_ptr(),
                    local_output.len(),
                    peer_output.as_const_ptr(),
                    peer_output.len(),
                )
            }
        } else {
            // SAFETY: only multi-peer lane outputs with a nonempty payload
            // window request the descriptor extension.
            unsafe {
                IvshmemMessagePort::attach_with_features(
                    local_output.as_ptr(),
                    local_output.len(),
                    peer_output.as_const_ptr(),
                    peer_output.len(),
                    requested_features,
                )
            }
        }?;
        // SAFETY: the attach contract above established exclusive local output
        // ownership for this target lane and no endpoint exists for the lane.
        let local_incarnation = unsafe { port.begin_session() }?;
        lease.mark_published();
        Ok(IvcPendingEndpoint {
            device: self,
            peer_id,
            session: Some(IvcPortSession::new(port, lease)),
            local_incarnation,
            observed_event: false,
            peer_epoch: PeerEpoch::default(),
            previous_state: None,
        })
    }

    fn ring_peer(&self, peer_id: u16) -> Result<(), IvshmemError> {
        self.device
            .ring_doorbell(u32::from(peer_id), DOORBELL_VECTOR)
    }

    fn take_events(&self, mask: u32) -> Result<u32, IvshmemError> {
        self.device.take_events(mask)
    }

    fn peer_epoch(&self, peer_id: u16) -> Result<u64, IvshmemError> {
        self.device.peer_epoch(u32::from(peer_id))
    }
}

/// Device identity visible to the application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvcDeviceInfo {
    role: IvcPeerRole,
    peer_id: u32,
    max_peers: u32,
}

impl IvcDeviceInfo {
    /// Legacy two-peer diagnostic role.
    pub const fn role(self) -> IvcPeerRole {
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
pub struct IvcPendingInfo {
    device: IvcDeviceInfo,
    peer_id: u16,
    local_incarnation: NonZeroU32,
}

impl IvcPendingInfo {
    /// Configured device profile.
    pub const fn device(self) -> IvcDeviceInfo {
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
pub struct IvcEndpointInfo {
    device: IvcDeviceInfo,
    peer_id: u16,
    local_incarnation: NonZeroU32,
    peer_incarnation: NonZeroU32,
    observed_event: bool,
}

impl IvcEndpointInfo {
    /// Configured device profile.
    pub const fn device(self) -> IvcDeviceInfo {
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
pub struct IvcPendingEndpoint<'a> {
    device: &'a IvcDevice,
    peer_id: u16,
    session: Option<IvcPortSession<'a>>,
    local_incarnation: NonZeroU32,
    observed_event: bool,
    peer_epoch: PeerEpoch,
    previous_state: Option<IvshmemSessionState>,
}

impl<'a> IvcPendingEndpoint<'a> {
    /// Returns the waiting-state metadata used by application diagnostics.
    pub const fn info(&self) -> IvcPendingInfo {
        IvcPendingInfo {
            device: self.device.info(),
            peer_id: self.peer_id,
            local_incarnation: self.local_incarnation,
        }
    }

    /// Polls the handshake, device events, and peer wakeups until both sides
    /// share a ready session or `timeout` expires.
    pub fn wait_ready(mut self, timeout: Duration) -> Result<IvcEndpoint<'a>, IvcDeviceError> {
        let started = Instant::now();
        loop {
            if let Some(endpoint) = self.poll_ready_once()? {
                return Ok(endpoint);
            }
            if started.elapsed() >= timeout {
                return Err(IvcDeviceError::SessionTimeout);
            }
            thread::sleep(HANDSHAKE_POLL_DELAY);
        }
    }

    fn poll_ready_once(&mut self) -> Result<Option<IvcEndpoint<'a>>, IvcDeviceError> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let state = self.port_mut()?.poll_handshake()?;
        self.peer_epoch.observe(self.device, self.peer_id)?;
        match state {
            IvshmemSessionState::Ready { local, peer } => {
                if local != self.local_incarnation {
                    return Err(IvcDeviceError::IncarnationMismatch {
                        expected: self.local_incarnation,
                        actual: local,
                    });
                }
                let mut session = self.session.take().ok_or(IvcDeviceError::SessionReset)?;
                let endpoints = match session.port_mut().try_connect() {
                    Ok(endpoints) => endpoints,
                    Err(error) => {
                        // SAFETY: no Message V1 endpoint was created, and this
                        // pending session still owns the sole local port.
                        unsafe { session.port_mut().invalidate_session() };
                        session._lease.mark_reusable();
                        let _ = self.device.ring_peer(self.peer_id);
                        return Err(error.into());
                    }
                };
                let (sender, receiver) = endpoints.into_parts();
                Ok(Some(IvcEndpoint::new(
                    self.device,
                    session,
                    sender,
                    receiver,
                    IvcEndpointInfo {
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
                self.observed_event |= self.device.take_events(EVENT_VECTOR_0)? != 0;
                Ok(None)
            }
            state => Err(IvcDeviceError::UnexpectedSessionState { state }),
        }
    }

    fn close_session(mut self) -> Result<(), IvcDeviceError> {
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        // SAFETY: a pending session has not created any Message V1 endpoint,
        // and `close_session` consumes its sole local protocol handle.
        unsafe { session.port_mut().invalidate_session() };
        session._lease.mark_reusable();
        self.device.ring_peer(self.peer_id)?;
        Ok(())
    }

    fn port_mut(&mut self) -> Result<&mut IvshmemMessagePort<'a>, IvcDeviceError> {
        self.session
            .as_mut()
            .map(IvcPortSession::port_mut)
            .ok_or(IvcDeviceError::SessionReset)
    }
}

/// Connected logical Message V1 endpoint.
///
/// Fields drop in declaration order: local sender and receiver endpoints are
/// released before the session lease. The lease closes the device slot without
/// invalidating the shared channel, allowing the peer to consume the last ACK.
pub struct IvcEndpoint<'a> {
    sender: Option<IvcMessageSender<'a>>,
    receiver: Option<IvcMessageReceiver<'a>>,
    session: IvcPortSession<'a>,
    device: &'a IvcDevice,
    peer_id: u16,
    info: IvcEndpointInfo,
    peer_epoch: PeerEpoch,
}

impl<'a> IvcEndpoint<'a> {
    const fn new(
        device: &'a IvcDevice,
        session: IvcPortSession<'a>,
        sender: IvcMessageSender<'a>,
        receiver: IvcMessageReceiver<'a>,
        info: IvcEndpointInfo,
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
    pub const fn info(&self) -> IvcEndpointInfo {
        self.info
    }

    fn payload_session(&self) -> Result<IvshmemPayloadSession<'a>, IvshmemPayloadError> {
        self.session.port().open_payload_session()
    }

    fn wake_peer(&self) -> Result<(), IvcDeviceError> {
        self.device.ring_peer(self.peer_id)?;
        Ok(())
    }

    fn observe_event(&self) -> Result<bool, IvcDeviceError> {
        // The profile has one event vector. Treat it only as a wake hint:
        // callers check their own lane ring and epoch before waiting again, so
        // one session acknowledging the vector cannot consume another lane's
        // progress.
        Ok(self.device.take_events(EVENT_VECTOR_0)? != 0)
    }

    fn ensure_session_current(&mut self) -> Result<(), IvcDeviceError> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        if !self.session.port().is_session_current() {
            return Err(IvcDeviceError::SessionReset);
        }
        self.peer_epoch.observe(self.device, self.peer_id)
    }

    fn wait_for_shared_progress(
        &mut self,
        maximum_delay: Duration,
    ) -> Result<bool, IvcDeviceError> {
        self.ensure_session_current()?;
        let observed = self.observe_event()?;
        if !maximum_delay.is_zero() {
            thread::sleep(cmp::min(maximum_delay, RECORD_POLL_DELAY));
        }
        self.ensure_session_current()?;
        Ok(observed)
    }

    fn try_send_complete(&mut self, input: &[u8]) -> Result<bool, IvcError> {
        self.ensure_session_current().map_err(map_device_error)?;
        let sender = self.sender.as_mut().ok_or(IvcError::SessionReset)?;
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
            Err(IvcMessageError::SlotFull) => {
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
            return Err(IvcError::SessionReset);
        }
        self.wake_peer().map_err(map_device_error)?;
        Ok(true)
    }

    fn try_receive_complete(&mut self, output: &mut [u8]) -> Result<Option<usize>, IvcError> {
        self.ensure_session_current().map_err(map_device_error)?;
        let Some(message_len) = self
            .receiver
            .as_mut()
            .ok_or(IvcError::SessionReset)?
            .peek_message_meta()
            .map_err(map_message_error)?
            .map(|meta| meta.len())
        else {
            return Ok(None);
        };
        if message_len > IVC_MAX_RECORD_BYTES as u64 {
            return Err(IvcError::MessageTooLarge { len: message_len });
        }
        if message_len == 0 {
            return Err(IvcError::InvalidMessageLength { len: 0 });
        }
        let message_len = usize::try_from(message_len)
            .map_err(|_| IvcError::MessageTooLarge { len: message_len })?;
        if message_len > output.len() {
            return Err(IvcError::BufferTooSmall {
                required: message_len,
                available: output.len(),
            });
        }

        let progress = self
            .receiver
            .as_mut()
            .ok_or(IvcError::SessionReset)?
            .try_read(&mut output[..message_len])
            .map_err(map_message_error)?;
        if !progress.is_complete() || progress.written() != message_len {
            return Err(IvcError::SessionReset);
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

    fn close_session(mut self) -> Result<(), IvcDeviceError> {
        self.sender = None;
        self.receiver = None;
        // SAFETY: both Message V1 endpoints derived from this port were dropped
        // above, and the session owns the sole local protocol handle. No safe
        // borrow of this endpoint remains because `close_session` consumes it.
        unsafe { self.session.port_mut().invalidate_session() };
        self.session._lease.mark_reusable();
        self.wake_peer()
    }
}

impl MessageRecordEndpoint for IvcEndpoint<'_> {
    type Error = IvcDeviceError;

    fn start_record(&mut self, record_len: u64) -> Result<(), Self::Error> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        self.sender
            .as_mut()
            .ok_or(IvcDeviceError::SessionReset)?
            .start_message(record_len)?;
        Ok(())
    }

    fn write_record(&mut self, input: &[u8]) -> Result<RecordProgress, Self::Error> {
        self.peer_epoch.observe(self.device, self.peer_id)?;
        let progress = self
            .sender
            .as_mut()
            .ok_or(IvcDeviceError::SessionReset)?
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
            .ok_or(IvcDeviceError::SessionReset)?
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
            .ok_or(IvcDeviceError::SessionReset)?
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
        if self
            .sender
            .as_ref()
            .ok_or(IvcDeviceError::SessionReset)?
            .available_slots()
            == IVC_RING_CAPACITY
        {
            // Recovered credit is the delivery linearization point. A peer may
            // stop immediately after its final read, so this evidence outranks
            // a later epoch change.
            return Ok(true);
        }
        self.peer_epoch.observe(self.device, self.peer_id)?;
        if !self.session.port().is_session_current() {
            return Err(IvcMessageError::SessionLost.into());
        }
        Ok(false)
    }

    fn wait_for_progress(&mut self) -> Result<bool, Self::Error> {
        let peer_id = self.peer_id;
        self.peer_epoch.observe(self.device, peer_id)?;
        if !self.session.port().is_session_current() {
            return Err(IvcMessageError::SessionLost.into());
        }
        let observed = self.observe_event()?;
        thread::sleep(RECORD_POLL_DELAY);
        self.peer_epoch.observe(self.device, peer_id)?;
        Ok(observed)
    }
}

/// Opaque unified IVC session.
///
/// The session owns either the in-progress handshake or the connected Message
/// V1 endpoint. Methods requiring `&mut self` serialize all calls on the
/// session. The device must outlive the session; `ivc_close` consumes the
/// session by value.
pub struct IvcSession<'a> {
    state: SessionProgress<'a>,
    peer_id: u16,
    failed: bool,
}

enum SessionProgress<'a> {
    Pending(IvcPendingEndpoint<'a>),
    Ready(IvcEndpoint<'a>),
    Reset,
}

impl<'a> IvcSession<'a> {
    /// Returns the logical remote peer selected when this session was opened.
    pub const fn peer_id(&self) -> u16 {
        self.peer_id
    }

    fn ensure_ready(&mut self, deadline: OperationDeadline) -> Result<(), IvcError> {
        if self.failed {
            return Err(IvcError::SessionReset);
        }
        loop {
            let state = mem::replace(&mut self.state, SessionProgress::Reset);
            match state {
                SessionProgress::Reset => {
                    self.failed = true;
                    return Err(IvcError::SessionReset);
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
                            return Err(IvcError::SessionReset);
                        }
                        Err(error) => return Err(IvcError::Device(error)),
                    }
                }
            }

            let remaining = deadline.remaining();
            if remaining.is_zero() {
                return Err(IvcError::TimedOut);
            }
            thread::sleep(cmp::min(remaining, HANDSHAKE_POLL_DELAY));
        }
    }

    fn endpoint_mut(&mut self) -> Result<&mut IvcEndpoint<'a>, IvcError> {
        if self.failed {
            return Err(IvcError::SessionReset);
        }
        match &mut self.state {
            SessionProgress::Ready(endpoint) => Ok(endpoint),
            SessionProgress::Pending(_) | SessionProgress::Reset => Err(IvcError::SessionReset),
        }
    }

    fn record_error(&mut self, error: IvcError) -> IvcError {
        if matches!(&error, IvcError::SessionReset) {
            self.failed = true;
        }
        error
    }

    fn close(self) -> Result<(), IvcError> {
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
pub struct IvcPeerList {
    local_peer_id: u16,
    max_peers: u16,
    next_peer_id: u16,
}

impl Iterator for IvcPeerList {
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

impl ExactSizeIterator for IvcPeerList {}

/// Lists logical peer slots excluding this guest's own slot.
///
/// The result is allocation-free and may be iterated without exposing PCI
/// identities or device discovery details.
pub fn ivc_list_peers(device: &IvcDevice) -> IvcPeerList {
    IvcPeerList {
        local_peer_id: device.local_peer_id(),
        max_peers: device.device.max_peers() as u16,
        next_peer_id: 0,
    }
}

/// Opens the pair profile's unified message session without waiting for the
/// peer.
///
/// The returned pending session completes its handshake during the first
/// `ivc_send` or `ivc_recv` call. A zero timeout performs one nonblocking
/// progress attempt; a positive timeout is bounded and preserves the pending
/// handshake when it expires.
///
/// Message-lane profiles have more than one addressable peer and return
/// [`IvcError::PeerRequired`]; use [`ivc_open_peer`] on those profiles.
pub fn ivc_open(device: &IvcDevice) -> Result<IvcSession<'_>, IvcError> {
    let pending = device.open_endpoint().map_err(map_device_error)?;
    let peer_id = pending.info().peer_id();
    Ok(IvcSession {
        state: SessionProgress::Pending(pending),
        peer_id,
        failed: false,
    })
}

/// Opens one logical peer lane without waiting for that peer.
///
/// Different remote peers may have concurrent sessions borrowed from the same
/// `IvcDevice`. Opening a second session for the same lane returns
/// [`IvcError::SessionAlreadyOpen`]. Unknown and local peer IDs are rejected.
pub fn ivc_open_peer(device: &IvcDevice, peer_id: u16) -> Result<IvcSession<'_>, IvcError> {
    let pending = device
        .open_peer_endpoint(peer_id)
        .map_err(map_device_error)?;
    Ok(IvcSession {
        state: SessionProgress::Pending(pending),
        peer_id,
        failed: false,
    })
}

/// Sends one complete 1..=48-byte message.
///
/// `timeout_ms` includes handshake and outbound ring-capacity waits. The call
/// never leaves a partial record active after returning `TimedOut`.
pub fn ivc_send(
    session: &mut IvcSession<'_>,
    message: &[u8],
    timeout_ms: i32,
) -> Result<(), IvcError> {
    if message.is_empty() {
        return Err(IvcError::InvalidArgument {
            argument: "empty outgoing message",
        });
    }
    if message.len() > IVC_MAX_RECORD_BYTES {
        return Err(IvcError::MessageTooLarge {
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
            return Err(IvcError::TimedOut);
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
pub fn ivc_recv(
    session: &mut IvcSession<'_>,
    output: &mut [u8],
    timeout_ms: i32,
) -> Result<usize, IvcError> {
    if output.is_empty() {
        return Err(IvcError::InvalidArgument {
            argument: "empty receive buffer",
        });
    }
    let deadline = OperationDeadline::new(timeout_ms)?;
    session.ensure_ready(deadline)?;

    loop {
        let outcome = session.endpoint_mut()?.try_receive_complete(output);
        match outcome {
            Ok(Some(message_len)) => return Ok(message_len),
            Ok(None) if deadline.remaining().is_zero() => return Err(IvcError::TimedOut),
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
/// the checked local shared window through `fill`, commits the descriptor, and
/// rings the peer doorbell. It returns after the descriptor is published; it
/// does not wait for the peer acknowledgement in the same call. The next write
/// observes credit again before publishing.
///
/// `timeout_ms == 0` performs one nonblocking attempt. Positive values are
/// bounded by [`IVC_MAX_TIMEOUT_MS`] and include handshake and credit polling,
/// but not work performed by `fill` after a writer is reserved.
///
/// # Safety
///
/// The peer and host must be trusted to preserve the ivshmem ownership and
/// session protocol. The caller must ensure that:
///
/// - No other local access aliases the shared payload range while `fill` runs
///   or until sender credit is recovered.
/// - The peer does not write this guest's owner payload window during the
///   write sequence.
/// - `fill` initializes every byte that the receiver may read and does not
///   retain the slice, a derived reference, or a raw pointer after it returns.
/// - A reset, detach, malicious peer, or external writer cannot occur while
///   Rust references derived from the shared mapping are live.
///
/// Callers that require volatile or direct access can derive a raw pointer from
/// the callback slice, but that pointer may only be used before `fill` returns.
///
/// If `commit` succeeds but the doorbell or post-commit session validation
/// fails, the descriptor is already visible to a polling peer while this
/// function reports the error.
pub unsafe fn ivc_write_shared(
    session: &mut IvcSession<'_>,
    offset: u32,
    len: u32,
    timeout_ms: i32,
    fill: impl for<'bytes> FnOnce(&'bytes mut [u8]),
) -> Result<(), IvcError> {
    if len == 0 {
        return Err(IvcError::InvalidArgument {
            argument: "shared payload length must be nonzero",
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
            return Err(IvcError::TimedOut);
        }
        polls += 1;

        if shared_send_credit(session, payload)? {
            break;
        }
        if deadline.remaining().is_zero() {
            return Err(IvcError::TimedOut);
        }
        shared_wait(session, deadline)?;
    }

    let commit = match session.endpoint_mut() {
        Ok(endpoint) => match endpoint.ensure_session_current() {
            Ok(()) => match payload.publish_payload(endpoint.session.port_mut(), offset, len) {
                // SAFETY: this module's public caller contract requires
                // exclusive access to the local shared bytes and forbids the
                // closure from retaining a reference or pointer.
                Ok(mut writer) => {
                    unsafe { writer.with_bytes_mut(fill) };
                    writer.commit().map_err(map_payload_error)
                }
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
/// checked read-only window is passed to `consume`; only after it returns does
/// the function acknowledge the descriptor and ring the peer doorbell.
///
/// `timeout_ms == 0` performs one nonblocking attempt. Positive values are
/// bounded by [`IVC_MAX_TIMEOUT_MS`] and use a fixed poll budget in addition to
/// the deadline. Work performed by `consume` is not included in the timeout.
///
/// # Safety
///
/// The peer and host must be trusted to preserve the ivshmem ownership and
/// session protocol. The caller must ensure that:
///
/// - The sender initialized every byte covered by the descriptor before
///   publishing it.
/// - The peer does not rewrite the payload window until the release and
///   doorbell are complete.
/// - No other local access aliases the peer payload range while `consume` runs.
/// - `consume` does not retain the slice, a derived reference, or a raw pointer
///   after it returns.
/// - A reset, detach, malicious peer, or external writer cannot occur while
///   Rust references derived from the shared mapping are live.
///
/// Callers that require volatile or direct access can derive a raw pointer from
/// the callback slice, but that pointer may only be used before `consume`
/// returns.
///
/// `consume` is invoked before the acknowledgement. If acknowledgement fails,
/// the function reports that error after `consume` has already observed the
/// bytes and may have completed caller side effects.
pub unsafe fn ivc_read_shared<R>(
    session: &mut IvcSession<'_>,
    timeout_ms: i32,
    consume: impl for<'bytes> FnOnce(&'bytes [u8]) -> R,
) -> Result<R, IvcError> {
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
            return Err(IvcError::TimedOut);
        }
        polls += 1;

        if let Some(view) = shared_poll(session, payload)? {
            break view;
        }
        if deadline.remaining().is_zero() {
            return Err(IvcError::TimedOut);
        }
        shared_wait(session, deadline)?;
    };

    // SAFETY: `shared_poll` validated the descriptor and live session. The
    // public caller contract requires an initialized, unmodified peer window
    // and forbids retaining a reference or pointer derived from this slice.
    let consumed = unsafe { view.with_bytes(consume) };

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
    Ok(consumed)
}

/// Closes and consumes one unified IVC session.
///
/// Safe Rust makes a null or reused handle unrepresentable. The consumed
/// endpoint invalidates the shared session and releases the device slot for a
/// later open. A doorbell failure is reported after the handle is consumed.
pub fn ivc_close(session: IvcSession<'_>) -> Result<(), IvcError> {
    session.close()
}

fn validate_shared_range(offset: u32, len: u32, available: usize) -> Result<(), IvcError> {
    let end = u64::from(offset) + u64::from(len);
    let end = usize::try_from(end).map_err(|_| IvcError::InvalidArgument {
        argument: "shared payload range overflows usize",
    })?;
    if len == 0 || end > available {
        return Err(IvcError::InvalidArgument {
            argument: "shared payload range is empty or outside the payload window",
        });
    }
    Ok(())
}

fn shared_send_credit<'a>(
    session: &mut IvcSession<'a>,
    payload: IvshmemPayloadSession<'a>,
) -> Result<bool, IvcError> {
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
    session: &mut IvcSession<'a>,
    payload: IvshmemPayloadSession<'a>,
) -> Result<Option<IvshmemPayloadView<'a>>, IvcError> {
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

fn shared_wait(session: &mut IvcSession<'_>, deadline: OperationDeadline) -> Result<(), IvcError> {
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

fn shared_notify(session: &mut IvcSession<'_>) -> Result<(), IvcError> {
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
    fn new(timeout_ms: i32) -> Result<Self, IvcError> {
        if !(0..=IVC_MAX_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(IvcError::InvalidArgument {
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

/// Errors reported by the configured ArceOS IVC device adapter.
#[derive(Debug, Error)]
pub enum IvcDeviceError {
    /// PCI discovery or BAR access failed.
    #[error("ivshmem device error: {0}")]
    Device(#[from] IvshmemError),
    /// Message V1 attach, handshake, or connection failed.
    #[error("ivshmem message error: {0}")]
    MessagePort(#[from] IvshmemMessageError),
    /// Logical Message V1 send or receive failed.
    #[error("IVC message error: {0}")]
    Message(#[from] IvcMessageError),
    /// The configured role does not match the guest peer slot.
    #[error("IVC role {role:?} expects peer {expected}, guest is peer {actual}")]
    RoleMismatch {
        /// Configured asymmetric role.
        role: IvcPeerRole,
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
    #[error("unsupported IVC profile: max_peers={max_peers}, message_lanes={message_lanes}")]
    UnsupportedProfile {
        /// Advertised peer count.
        max_peers: u32,
        /// Whether per-target message lanes are enabled.
        message_lanes: bool,
    },
    /// A requested logical peer is local or outside the advertised profile.
    #[error(
        "IVC peer {peer_id} is invalid for local peer {local_peer_id} in a {max_peers}-peer \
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
    #[error("IVC profile with {max_peers} peers requires a peer id")]
    PeerRequired {
        /// Number of peers in the profile.
        max_peers: u32,
    },
    /// The selected logical lane already has an endpoint.
    #[error("the selected ivshmem peer lane is already open")]
    SessionAlreadyOpen,
    /// A previous endpoint on this lane closed without invalidating its
    /// peer-readable session, so this lane cannot start another session.
    #[error("the selected ivshmem peer lane is closed")]
    SessionClosed,
    /// The shared Message V1 incarnation no longer belongs to this endpoint.
    #[error("the configured ivshmem endpoint session was reset")]
    SessionReset,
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

/// Typed failures from the unified IVC message interface.
#[derive(Debug, Error)]
pub enum IvcError {
    /// An argument violates the IVC message contract (C `EINVAL`).
    #[error("invalid IVC argument: {argument}")]
    InvalidArgument {
        /// Rejected argument.
        argument: &'static str,
    },
    /// A record exceeds the unified message limit (C `EMSGSIZE`).
    #[error("IVC message length {len} exceeds {IVC_MAX_RECORD_BYTES} bytes")]
    MessageTooLarge {
        /// Declared or supplied record length.
        len: u64,
    },
    /// An inbound record does not fit the caller's receive buffer (C `ENOSPC`).
    #[error("IVC receive buffer has {available} bytes but the record requires {required}")]
    BufferTooSmall {
        /// Number of bytes required by the next record.
        required: usize,
        /// Number of writable bytes supplied by the caller.
        available: usize,
    },
    /// The next inbound record is empty, outside the 1..=48-byte contract.
    #[error("invalid IVC message length {len}")]
    InvalidMessageLength {
        /// Declared complete-message length.
        len: u64,
    },
    /// The peer or ring capacity was unavailable before timeout (C `EAGAIN`).
    #[error("IVC operation timed out")]
    TimedOut,
    /// The session incarnation changed and must be closed before reopening
    /// (C `EPIPE`).
    #[error("IVC session was reset")]
    SessionReset,
    /// The selected peer lane already owns an open session (C `EBUSY`).
    #[error("the selected IVC peer lane is already open")]
    SessionAlreadyOpen,
    /// A multi-peer profile needs an explicit peer selection (C
    /// `EDESTADDRREQ`).
    #[error("IVC profile with {max_peers} peers requires a peer id")]
    PeerRequired {
        /// Number of peers in the profile.
        max_peers: u32,
    },
    /// The advertised device profile has no unified IVC implementation (C
    /// `EOPNOTSUPP`).
    #[error("unsupported IVC profile with {max_peers} peers")]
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
    Device(#[from] IvcDeviceError),
    /// Message V1 framing or transport state failed.
    #[error(transparent)]
    Message(#[from] IvcMessageError),
}

fn is_session_reset(error: &IvcDeviceError) -> bool {
    matches!(
        error,
        IvcDeviceError::SessionClosed
            | IvcDeviceError::SessionReset
            | IvcDeviceError::PeerEpochChanged { .. }
            | IvcDeviceError::Message(
                IvcMessageError::SessionLost | IvcMessageError::CursorOutOfRange { .. }
            )
    )
}

fn map_device_error(error: IvcDeviceError) -> IvcError {
    if is_session_reset(&error) {
        IvcError::SessionReset
    } else {
        match error {
            IvcDeviceError::SessionAlreadyOpen => IvcError::SessionAlreadyOpen,
            IvcDeviceError::SessionTimeout => IvcError::TimedOut,
            IvcDeviceError::PeerRequired { max_peers } => IvcError::PeerRequired { max_peers },
            IvcDeviceError::UnsupportedProfile { max_peers, .. } => {
                IvcError::UnsupportedProfile { max_peers }
            }
            IvcDeviceError::InvalidPeer { .. } => IvcError::InvalidArgument {
                argument: "peer id is local or outside the advertised profile",
            },
            error => IvcError::Device(error),
        }
    }
}

fn map_message_error(error: IvcMessageError) -> IvcError {
    match error {
        IvcMessageError::SessionLost | IvcMessageError::CursorOutOfRange { .. } => {
            IvcError::SessionReset
        }
        error => IvcError::Message(error),
    }
}

fn map_payload_error(error: IvshmemPayloadError) -> IvcError {
    match error {
        IvshmemPayloadError::FeatureNotNegotiated | IvshmemPayloadError::WindowTooSmall { .. } => {
            IvcError::SharedPayloadUnsupported
        }
        IvshmemPayloadError::SessionChanged | IvshmemPayloadError::NotReady { .. } => {
            IvcError::SessionReset
        }
        IvshmemPayloadError::Message(IvshmemMessageError::SessionNotReady { .. }) => {
            IvcError::SessionReset
        }
        error => IvcError::SharedPayload(error),
    }
}
