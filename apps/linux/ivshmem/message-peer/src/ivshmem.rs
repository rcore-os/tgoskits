use std::{
    ffi::{CStr, c_char, c_int, c_void},
    fmt,
    fs::{File, OpenOptions},
    io,
    marker::PhantomData,
    mem,
    ops::Range,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        atomic::{self, AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use axivshmem::{
    IVSHMEM_LANE_MAX_PEERS, IVSHMEM_PCI_FEATURE_MESSAGE_LANES, IvshmemEndpoints,
    IvshmemFeatureNegotiation, IvshmemFeatures, IvshmemLaneLayout, IvshmemMessagePort,
    IvshmemPayloadSession, IvshmemSessionState, PeerEpochTracker,
};

use crate::record::{PendingEndpoint, session_lost};

const BAR_REGISTERS: u8 = 0;
const BAR_SHARED: u8 = 2;
const REGISTER_ID: usize = 0x00;
const REGISTER_MAX_PEERS: usize = 0x04;
const REGISTER_DOORBELL: usize = 0x0c;
const REGISTER_PAGE_SIZE: usize = 0x1000;
const REGISTER_COMMON_SIZE: usize = 0x18;
const REGISTER_OUTPUT_SIZE: usize = 0x1c;

const LEGACY_MAX_PEERS: u32 = 2;
const MAX_PROFILE_PEERS: u32 = IVSHMEM_LANE_MAX_PEERS;
const DOORBELL_VECTOR: u16 = 0;

const PAGE_SIZE: usize = 0x1000;
const STATE_TABLE_SIZE: usize = PAGE_SIZE;
const EXPECTED_COMMON_SIZE: usize = 0;
const POLL_INTERVAL: Duration = Duration::from_millis(25);

// This advisory lock coordinates every cooperating Linux writer. The guest
// initramfs fixes /tmp, and those writers must share this exact path and mount
// namespace; deriving it from TMPDIR would let environment differences bypass
// the lock.
const WRITER_LOCK_PATH: &str = "/tmp/linux-ivshmem-subscriber.lock";

#[repr(C)]
struct FfiDevice {
    _opaque: [u8; 0],
}

#[repr(C)]
struct FfiBackend {
    _opaque: [u8; 0],
}

#[repr(C)]
enum FfiBackendKind {
    Interrupt = 1,
}

unsafe extern "C" {
    fn ivshmem_find_device(bdf: *const c_char, out: *mut *mut FfiDevice) -> c_int;
    fn ivshmem_device_close(device: *mut FfiDevice);
    fn ivshmem_enable_device(device: *mut FfiDevice) -> c_int;
    fn ivshmem_map_bar(
        device: *mut FfiDevice,
        bar: u8,
        map: *mut *mut c_void,
        size: *mut usize,
    ) -> c_int;
    fn ivshmem_transport_features(device: *const FfiDevice) -> u32;
    fn ivshmem_bar2_is_write_back(device: *const FfiDevice) -> c_int;
    fn ivshmem_observe_peer_epoch(device: *const FfiDevice, peer: u16, epoch: *mut u64) -> c_int;
    fn ivshmem_read_reg32(device: *const FfiDevice, offset: u32) -> u32;
    fn ivshmem_write_reg32(device: *const FfiDevice, offset: u32, value: u32);
    fn ivshmem_backend_open(
        device: *mut FfiDevice,
        kind: FfiBackendKind,
        out: *mut *mut FfiBackend,
    ) -> c_int;
    fn ivshmem_backend_wait_event(backend: *mut FfiBackend, timeout_ms: c_int) -> c_int;
    fn ivshmem_backend_close(backend: *mut FfiBackend);
    fn ivshmem_strerror(error: c_int) -> *const c_char;
}

enum MessageProfile {
    LegacyPair,
    MessageLanes(IvshmemLaneLayout),
}

impl MessageProfile {
    fn from_metadata(features: u32, max_peers: u32, output_size: usize) -> Result<Self> {
        if features & IVSHMEM_PCI_FEATURE_MESSAGE_LANES != 0 {
            if max_peers < 3 {
                return Err(unsupported(
                    "message-lane capability requires at least three peers",
                ));
            }
            return IvshmemLaneLayout::new(max_peers, output_size)
                .map(Self::MessageLanes)
                .map_err(anyhow::Error::new);
        }
        if max_peers == LEGACY_MAX_PEERS {
            Ok(Self::LegacyPair)
        } else {
            Err(unsupported(
                "the ivshmem profile does not advertise message lanes",
            ))
        }
    }
}

fn unsupported(detail: impl fmt::Display) -> anyhow::Error {
    anyhow::Error::new(UnsupportedProfile).context(detail.to_string())
}

struct LaneLeases {
    claimed: [bool; MAX_PROFILE_PEERS as usize],
}

impl LaneLeases {
    const fn new() -> Self {
        Self {
            claimed: [false; MAX_PROFILE_PEERS as usize],
        }
    }

    fn claim(&mut self, peer: u32) -> Result<()> {
        let claimed = self
            .claimed
            .get_mut(peer as usize)
            .ok_or_else(|| anyhow::Error::new(InvalidPeer))?;
        if *claimed {
            return Err(LaneBusy { peer }.into());
        }
        *claimed = true;
        Ok(())
    }

    fn release(&mut self, peer: u32) {
        if let Some(claimed) = self.claimed.get_mut(peer as usize) {
            *claimed = false;
        }
    }
}

/// One verified ivshmem device with exclusive process-level writer ownership.
///
/// The legacy profile is a hard-coded two-peer link. A message-lane profile
/// keeps the same process-wide writer lock while leasing one disjoint owner
/// output lane for each remote peer.
pub struct ExclusiveDevice {
    device: Device,
    registers: Mapping,
    shared: Mapping,
    peer_id: u32,
    max_peers: u32,
    common_size: usize,
    output_size: usize,
    profile: MessageProfile,
    lane_leases: Mutex<LaneLeases>,
    register_lock: Mutex<()>,
    _writer_lock: WriterLock,
}

// SAFETY: the C device and mappings remain valid until every lane lease and
// session clone is dropped. Mutable lane ownership is protected by the lane
// mutex; BAR0 writes are serialized by the register mutex. Each session writes
// only its distinct owner lane, and peer lanes are consumed read-only.
unsafe impl Send for ExclusiveDevice {}
// SAFETY: shared access cannot create two sessions for one lane because the
// lease mutex is the sole authority for per-peer ownership.
unsafe impl Sync for ExclusiveDevice {}

impl ExclusiveDevice {
    pub fn open() -> Result<Self> {
        let writer_lock = WriterLock::acquire()?;
        let device = Device::find()?;
        device.enable()?;

        let registers = device.map_bar(BAR_REGISTERS)?;
        if registers.len < REGISTER_PAGE_SIZE {
            bail!(
                "BAR0 is {} bytes, expected at least {REGISTER_PAGE_SIZE:#x}",
                registers.len
            );
        }

        let peer_id = device.read_reg32(REGISTER_ID);
        let max_peers = device.read_reg32(REGISTER_MAX_PEERS);
        let common_size = usize::try_from(device.read_reg32(REGISTER_COMMON_SIZE))
            .context("ivshmem common size does not fit usize")?;
        let output_size = usize::try_from(device.read_reg32(REGISTER_OUTPUT_SIZE))
            .context("ivshmem output size does not fit usize")?;
        if max_peers == 0
            || max_peers > MAX_PROFILE_PEERS
            || peer_id >= max_peers
            || output_size == 0
        {
            return Err(unsupported(format!(
                "ivshmem profile mismatch: peer={peer_id} max_peers={max_peers} \
                 output={output_size:#x}"
            )));
        }
        if !common_size.is_multiple_of(PAGE_SIZE) || !output_size.is_multiple_of(PAGE_SIZE) {
            return Err(unsupported(format!(
                "ivshmem section geometry is not page aligned: common={common_size:#x} \
                 output={output_size:#x}"
            )));
        }
        if common_size != EXPECTED_COMMON_SIZE {
            return Err(unsupported(format!(
                "ivshmem common size is {common_size:#x}, expected {EXPECTED_COMMON_SIZE:#x}"
            )));
        }

        let features = device.transport_features();
        let profile = MessageProfile::from_metadata(features, max_peers, output_size)?;
        let required_bar2_size = STATE_TABLE_SIZE
            .checked_add(common_size)
            .and_then(|size| {
                usize::try_from(max_peers)
                    .ok()
                    .and_then(|peers| peers.checked_mul(output_size))
                    .and_then(|outputs| size.checked_add(outputs))
            })
            .ok_or_else(|| unsupported("ivshmem section geometry overflows BAR2"))?;

        let shared = device.map_bar(BAR_SHARED)?;
        if !shared.len.is_power_of_two() || !shared.len.is_multiple_of(PAGE_SIZE) {
            return Err(unsupported(format!(
                "BAR2 size {:#x} is not a page-aligned power of two",
                shared.len
            )));
        }
        if required_bar2_size > shared.len {
            return Err(unsupported(format!(
                "BAR2 is too small for the advertised geometry: {:#x} < {required_bar2_size:#x}",
                shared.len
            )));
        }

        Ok(Self {
            device,
            registers,
            shared,
            peer_id,
            max_peers,
            common_size,
            output_size,
            profile,
            lane_leases: Mutex::new(LaneLeases::new()),
            register_lock: Mutex::new(()),
            _writer_lock: writer_lock,
        })
    }

    pub const fn peer_id(&self) -> u32 {
        self.peer_id
    }

    pub const fn max_peers(&self) -> u32 {
        self.max_peers
    }

    pub const fn common_size(&self) -> usize {
        self.common_size
    }

    pub const fn output_size(&self) -> usize {
        self.output_size
    }

    pub const fn bar2_size(&self) -> usize {
        self.shared.len
    }

    pub fn supports_message_lanes(&self) -> bool {
        matches!(&self.profile, MessageProfile::MessageLanes(_))
    }

    pub fn legacy_remote_peer(&self) -> Option<u16> {
        match &self.profile {
            MessageProfile::LegacyPair => Some(u16::from(self.peer_id == 0)),
            MessageProfile::MessageLanes(_) => None,
        }
    }

    /// Creates the legacy profile's single endpoint for the built-in demo.
    ///
    /// The demo speaks the default protocol, so its connection keeps peer
    /// doorbells enabled for its whole lifetime.
    pub fn take_endpoint(&mut self) -> Result<PendingEndpoint<'_>> {
        let peer = self
            .legacy_remote_peer()
            .ok_or_else(|| anyhow::Error::new(PeerSelectionRequired))?;
        self.take_peer_endpoint(u32::from(peer), Arc::new(ConnectionNotify::new()))
    }

    fn message_lanes(&self) -> Result<&IvshmemLaneLayout> {
        match &self.profile {
            MessageProfile::MessageLanes(layout) => Ok(layout),
            MessageProfile::LegacyPair => Err(UnsupportedProfile.into()),
        }
    }

    pub fn message_peer_slots(&self) -> Result<Vec<u16>> {
        let _ = self.message_lanes()?;
        Ok((0..self.max_peers)
            .filter(|peer| *peer != self.peer_id)
            .map(|peer| peer as u16)
            .collect())
    }

    pub(crate) fn claim_lane(self: &Arc<Self>, peer: u32) -> Result<LaneLease> {
        if peer >= self.max_peers || peer == self.peer_id {
            return Err(InvalidPeer.into());
        }
        self.lane_leases
            .lock()
            .map_err(|_| anyhow!("ivshmem lane lease lock is poisoned"))?
            .claim(peer)?;
        Ok(LaneLease {
            device: Arc::clone(self),
            peer,
        })
    }

    /// Creates one lane endpoint and publishes this Linux peer's incarnation.
    ///
    /// The caller must hold the matching lane lease. An NC pair uses the
    /// UIO/MSI-X path; WB pairs and message-lane profiles poll so the
    /// managed-guest module needs no interrupt path and one shared vector is
    /// never consumed for only the first lane handle.
    ///
    /// `notify` is the connection's notification switch. The endpoint shares it
    /// with the handle so closing notifications silences every doorbell this
    /// session would otherwise write, without changing the shared-memory
    /// protocol.
    pub(crate) fn take_peer_endpoint(
        &self,
        peer: u32,
        notify: Arc<ConnectionNotify>,
    ) -> Result<PendingEndpoint<'_>> {
        let (local, remote) = self.endpoint_sections(peer)?;
        let local_pointer = self.shared_pointer(local.clone())?;
        let remote_pointer = self.shared_pointer(remote.clone())?;

        let registers = Registers {
            backend: AdapterRegisterBackend {
                device: self.device.raw,
                _device: PhantomData,
            },
            len: self.registers.len,
            max_peers: self.max_peers,
            local_peer_id: u16::try_from(self.peer_id)
                .context("ivshmem local peer does not fit u16")?,
            remote_peer_id: u16::try_from(peer).context("ivshmem peer does not fit u16")?,
            register_lock: &self.register_lock,
            notify,
        };
        let local_epoch_value = registers.observe_epoch(registers.local_peer_id)?;
        let remote_epoch_value = registers.observe_epoch(registers.remote_peer_id)?;
        let local_epoch = PeerEpoch::from_epoch(local_epoch_value);
        let remote_epoch = PeerEpoch::from_epoch(remote_epoch_value);

        let requested_features = match &self.profile {
            MessageProfile::LegacyPair => IvshmemFeatures::NONE,
            MessageProfile::MessageLanes(layout) => {
                let local_payload = layout.payload_range(self.peer_id, peer)?;
                let peer_payload = layout.payload_range(peer, self.peer_id)?;
                if local_payload.is_empty() || peer_payload.is_empty() {
                    IvshmemFeatures::NONE
                } else {
                    IvshmemFeatures::PAYLOAD_DESCRIPTOR
                }
            }
        };

        // SAFETY: `endpoint_sections` checked both full lane ranges against the
        // live BAR2 mapping. The lane lease guarantees one local writer; the
        // remote range is consumed through the port's read-only atomic view.
        // Direct payloads are requested only for explicit nonempty multi lanes;
        // the legacy pair retains its original whole-output offsets.
        // `attach_lane` re-checks both ranges against the profile lane stride,
        // so a whole owner output can never be attached as one lane channel.
        let attached = match &self.profile {
            MessageProfile::MessageLanes(layout) => unsafe {
                IvshmemMessagePort::attach_lane(
                    local_pointer.as_ptr(),
                    local.end - local.start,
                    remote_pointer.as_ptr().cast_const(),
                    remote.end - remote.start,
                    *layout,
                    requested_features,
                )
            },
            MessageProfile::LegacyPair => unsafe {
                IvshmemMessagePort::attach_with_features(
                    local_pointer.as_ptr(),
                    local.end - local.start,
                    remote_pointer.as_ptr().cast_const(),
                    remote.end - remote.start,
                    requested_features,
                )
            },
        };
        let port = attached.context("failed to attach the ivshmem Message V1 port")?;
        let events = match &self.profile {
            MessageProfile::LegacyPair if self.device.bar2_is_write_back() => {
                SessionEvents::Polling
            }
            MessageProfile::LegacyPair => SessionEvents::Interrupt(EventBackend::open(self)?),
            MessageProfile::MessageLanes(_) => SessionEvents::Polling,
        };
        let mut session = MessageSession {
            port,
            events,
            registers,
            local_epoch,
            remote_epoch,
            started: false,
        };
        let local_incarnation = session.begin_session_with_epoch(local_epoch_value)?;
        session.ring_peer()?;
        Ok(PendingEndpoint::new(session, local_incarnation))
    }

    fn endpoint_sections(&self, peer: u32) -> Result<(Range<usize>, Range<usize>)> {
        if peer >= self.max_peers || peer == self.peer_id {
            return Err(InvalidPeer.into());
        }
        let (local, remote) = match &self.profile {
            MessageProfile::LegacyPair => {
                if peer != u32::from(self.peer_id == 0) {
                    return Err(InvalidPeer.into());
                }
                (
                    self.legacy_output_section(self.peer_id)?,
                    self.legacy_output_section(peer)?,
                )
            }
            MessageProfile::MessageLanes(_) => (
                self.message_lane_section(self.peer_id, peer)?,
                self.message_lane_section(peer, self.peer_id)?,
            ),
        };
        self.checked_section(&local)?;
        self.checked_section(&remote)?;
        if local.start < remote.end && remote.start < local.end {
            bail!("local and peer ivshmem lane ranges overlap");
        }
        Ok((local, remote))
    }

    fn legacy_output_section(&self, peer: u32) -> Result<Range<usize>> {
        let start = self.owner_output_start(peer)?;
        let end = start
            .checked_add(self.output_size)
            .ok_or_else(|| anyhow!("ivshmem output range overflow"))?;
        Ok(start..end)
    }

    fn message_lane_section(&self, owner: u32, target: u32) -> Result<Range<usize>> {
        let MessageProfile::MessageLanes(layout) = &self.profile else {
            return Err(UnsupportedProfile.into());
        };
        let lane = layout.lane_range(owner, target)?;
        let owner_start = self.owner_output_start(owner)?;
        let start = owner_start
            .checked_add(lane.start)
            .ok_or_else(|| anyhow!("ivshmem lane offset overflow"))?;
        let end = owner_start
            .checked_add(lane.end)
            .ok_or_else(|| anyhow!("ivshmem lane range overflow"))?;
        Ok(start..end)
    }

    fn owner_output_start(&self, owner: u32) -> Result<usize> {
        let owner = usize::try_from(owner).context("ivshmem owner does not fit usize")?;
        STATE_TABLE_SIZE
            .checked_add(self.common_size)
            .and_then(|base| {
                owner
                    .checked_mul(self.output_size)
                    .and_then(|relative| base.checked_add(relative))
            })
            .ok_or_else(|| anyhow!("ivshmem output offset overflow"))
    }

    fn checked_section(&self, range: &Range<usize>) -> Result<()> {
        if !range.start.is_multiple_of(PAGE_SIZE)
            || !range.end.is_multiple_of(PAGE_SIZE)
            || range.start >= range.end
            || range.end > self.shared.len
        {
            bail!(
                "ivshmem lane range {:#x}..{:#x} is not a page-aligned BAR2 section",
                range.start,
                range.end
            );
        }
        Ok(())
    }

    fn shared_pointer(&self, range: Range<usize>) -> Result<NonNull<u8>> {
        self.checked_section(&range)?;
        // SAFETY: the checked section is wholly inside the live BAR2 mapping.
        Ok(unsafe { NonNull::new_unchecked(self.shared.pointer.as_ptr().add(range.start)) })
    }
}

pub(crate) struct LaneLease {
    device: Arc<ExclusiveDevice>,
    peer: u32,
}

impl Drop for LaneLease {
    fn drop(&mut self) {
        if let Ok(mut leases) = self.device.lane_leases.lock() {
            leases.release(self.peer);
        }
    }
}

enum SessionEvents<'a> {
    Interrupt(EventBackend<'a>),
    Polling,
}

impl SessionEvents<'_> {
    fn wait(&self, timeout_ms: c_int) -> Result<WaitResult> {
        match self {
            Self::Interrupt(backend) => backend.wait_event(timeout_ms),
            Self::Polling => {
                let wait = if timeout_ms < 0 {
                    POLL_INTERVAL
                } else {
                    Duration::from_millis(timeout_ms as u64).min(POLL_INTERVAL)
                };
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
                Ok(WaitResult::Timeout)
            }
        }
    }
}

/// One Message V1 lane and its notification source.
///
/// Fields drop in declaration order, so the port and event source are released
/// before the `ExclusiveDevice` that owns their BAR mappings.
pub struct MessageSession<'a> {
    port: IvshmemMessagePort<'a>,
    events: SessionEvents<'a>,
    registers: DeviceRegisters<'a>,
    local_epoch: PeerEpoch,
    remote_epoch: PeerEpoch,
    started: bool,
}

impl<'a> MessageSession<'a> {
    /// Publishes this lane's session with the observed local slot epoch.
    ///
    /// The epoch travels in the channel header, so a peer that observes a
    /// rebuilt slot rejects the session even when the incarnation counter
    /// restarted from the same value.
    pub fn begin_session_with_epoch(&mut self, local_epoch: u64) -> Result<std::num::NonZeroU32> {
        if self.started {
            bail!("the ivshmem Message V1 session was already initialized");
        }
        self.started = true;
        // SAFETY: the per-peer lease is held by the enclosing ABI handle and
        // this port was just attached without an existing endpoint.
        unsafe { self.port.begin_session_with_epoch(local_epoch) }
            .context("failed to publish the ivshmem Message V1 session")
    }

    pub fn poll_handshake(&mut self) -> Result<IvshmemSessionState> {
        self.port
            .poll_handshake()
            .context("ivshmem Message V1 handshake failed")
    }

    pub fn session_state(&self) -> Result<IvshmemSessionState> {
        self.port
            .session_state()
            .context("failed to inspect the ivshmem Message V1 state")
    }

    pub(crate) fn observe_epochs(&mut self) -> Result<()> {
        self.local_epoch
            .observe(&self.registers, self.registers.local_peer_id)?;
        self.remote_epoch
            .observe(&self.registers, self.registers.remote_peer_id)
    }

    pub(crate) fn epochs_current(&self) -> Result<bool> {
        Ok(self
            .local_epoch
            .is_current(&self.registers, self.registers.local_peer_id)?
            && self
                .remote_epoch
                .is_current(&self.registers, self.registers.remote_peer_id)?)
    }

    pub fn try_connect(&mut self) -> Result<IvshmemEndpoints<'a>> {
        self.port
            .try_connect()
            .context("failed to connect the ivshmem Message V1 session")
    }

    pub fn try_connect_with_features(
        &mut self,
    ) -> Result<(IvshmemEndpoints<'a>, IvshmemFeatureNegotiation)> {
        self.port
            .try_connect_with_features()
            .context("failed to connect the ivshmem Message V1 session")
    }

    pub fn open_payload_session(&self) -> Result<IvshmemPayloadSession<'a>> {
        self.port
            .open_payload_session()
            .context("failed to open the ivshmem direct-payload session")
    }

    pub(crate) fn port_mut(&mut self) -> &mut IvshmemMessagePort<'a> {
        &mut self.port
    }

    pub fn ring_peer(&self) -> Result<()> {
        self.registers.ring_peer()
    }

    pub fn wait_event(&self, timeout_ms: c_int) -> Result<WaitResult> {
        self.events.wait(timeout_ms)
    }

    pub fn invalidate_session(&mut self) {
        if !self.started {
            return;
        }
        // SAFETY: every endpoint derived from this port is dropped before
        // MessageSession or LinuxMessageEndpoint invalidation runs, and the
        // per-lane lease keeps this output lane exclusively owned.
        unsafe { self.port.invalidate_session() };
        self.started = false;
        // Best effort: wake the peer after publishing the invalid header.
        let _ = self.registers.ring_peer();
    }
}

impl Drop for MessageSession<'_> {
    fn drop(&mut self) {
        self.invalidate_session();
    }
}

#[derive(Clone, Copy, Default)]
struct PeerEpoch {
    tracker: Option<PeerEpochTracker>,
}

impl PeerEpoch {
    /// Seeds the tracker from the epoch observed when the session began.
    ///
    /// Zero means this peer's host epoch has not been published yet, which is
    /// not a generation and therefore not a baseline.
    fn from_epoch(epoch: u64) -> Self {
        Self {
            tracker: (epoch != 0).then(|| PeerEpochTracker::new(epoch)),
        }
    }

    fn observe(&mut self, registers: &DeviceRegisters<'_>, peer_id: u16) -> Result<()> {
        let observed = registers.observe_epoch(peer_id)?;
        // Zero means this peer's host epoch has not been published yet.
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
        Err(session_lost(format!(
            "ivshmem peer epoch changed from {:#x} to {observed:#x}",
            tracker.initial()
        )))
    }

    fn is_current(&self, registers: &DeviceRegisters<'_>, peer_id: u16) -> Result<bool> {
        let observed = registers.observe_epoch(peer_id)?;
        // `PeerEpochTracker` is `Copy`, so this probe never latches loss; the
        // next `observe` call reports the change through its own path.
        Ok(match self.tracker {
            Some(mut tracker) => observed == 0 || tracker.observe(observed),
            None => true,
        })
    }
}

/// Connection-wide notification policy shared by an ABI handle and its session.
pub(crate) struct ConnectionNotify {
    enabled: AtomicBool,
}

impl ConnectionNotify {
    pub(crate) const fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
        }
    }

    pub(crate) fn set(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

/// Register operations needed to observe epochs and notify a peer.
///
/// Implementations must address the live BAR0 mapping owned by the enclosing
/// `ExclusiveDevice`; `Registers` validates the fixed doorbell range and
/// serializes writers before writing.
trait RegisterBackend {
    fn observe_peer_epoch(&self, peer_id: u16) -> Result<u64>;
    fn write_reg32(&self, offset: u32, value: u32);
}

struct AdapterRegisterBackend<'a> {
    device: NonNull<FfiDevice>,
    _device: PhantomData<&'a ExclusiveDevice>,
}

impl RegisterBackend for AdapterRegisterBackend<'_> {
    fn observe_peer_epoch(&self, peer_id: u16) -> Result<u64> {
        let mut epoch = 0;
        // SAFETY: the device handle is live for this borrow and `epoch` is a
        // valid initialized output slot for exactly one u64 value.
        let result =
            unsafe { ivshmem_observe_peer_epoch(self.device.as_ptr(), peer_id, &mut epoch) };
        check_adapter("observe ivshmem peer epoch", result)?;
        Ok(epoch)
    }

    fn write_reg32(&self, offset: u32, value: u32) {
        // SAFETY: this backend is constructed only for the live
        // `ExclusiveDevice` whose BAR0 mapping was validated on open.
        // `Registers::ring_peer` checks the doorbell range and serializes
        // writers before calling here.
        unsafe {
            ivshmem_write_reg32(self.device.as_ptr(), offset, value);
        }
    }
}

struct Registers<'a, B: RegisterBackend> {
    backend: B,
    len: usize,
    max_peers: u32,
    local_peer_id: u16,
    remote_peer_id: u16,
    register_lock: &'a Mutex<()>,
    /// Shared with the owning handle: zero silences every peer notification.
    notify: Arc<ConnectionNotify>,
}

type DeviceRegisters<'a> = Registers<'a, AdapterRegisterBackend<'a>>;

impl<B: RegisterBackend> Registers<'_, B> {
    fn observe_epoch(&self, peer_id: u16) -> Result<u64> {
        self.backend.observe_peer_epoch(peer_id)
    }

    /// Publishes all prior shared-memory stores before ringing the peer.
    pub fn ring_peer(&self) -> Result<()> {
        // A silent connection makes progress through the shared rings alone, so
        // the doorbell write is skipped before any register is validated or
        // touched. The flag is stored by the serialized caller of
        // `ivshmem_set_notify`, which is the only writer.
        if !self.notify.enabled() {
            return Ok(());
        }
        let target = u32::from(self.remote_peer_id);
        if target >= self.max_peers || target > u32::from(u16::MAX) {
            bail!(
                "cannot ring ivshmem peer {target} with max_peers={}",
                self.max_peers
            );
        }
        let value = (target << 16) | u32::from(DOORBELL_VECTOR);
        self.check_register(REGISTER_DOORBELL, mem::size_of::<u32>())?;
        let _register_guard = self
            .register_lock
            .lock()
            .map_err(|_| anyhow!("ivshmem register lock is poisoned"))?;

        atomic::fence(Ordering::SeqCst);
        self.backend.write_reg32(REGISTER_DOORBELL as u32, value);
        Ok(())
    }

    fn check_register(&self, offset: usize, width: usize) -> Result<()> {
        let end = offset
            .checked_add(width)
            .ok_or_else(|| anyhow!("BAR0 register range overflows"))?;
        if !offset.is_multiple_of(mem::align_of::<u32>()) || end > self.len {
            bail!("BAR0 register access {offset:#x}..{end:#x} is invalid");
        }
        Ok(())
    }
}

struct EventBackend<'a> {
    backend: NonNull<FfiBackend>,
    _device: PhantomData<&'a ExclusiveDevice>,
}

impl<'a> EventBackend<'a> {
    pub fn wait_event(&self, timeout_ms: c_int) -> Result<WaitResult> {
        // SAFETY: the backend is non-null, borrowed from the live device, and
        // was opened with the interrupt-kind enum below.
        let result = unsafe { ivshmem_backend_wait_event(self.backend.as_ptr(), timeout_ms) };
        match result {
            0 => Ok(WaitResult::Timeout),
            1 => Ok(WaitResult::Interrupt),
            code => Err(AdapterError::new("wait for ivshmem MSI-X/UIO event", code).into()),
        }
    }

    fn open(device: &'a ExclusiveDevice) -> Result<Self> {
        let mut backend = ptr::null_mut();
        // SAFETY: the device handle is live and `backend` is a valid output
        // slot. The only construction path requests INTERRUPT, so polling is
        // never selected as a fallback.
        let result = unsafe {
            ivshmem_backend_open(
                device.device.raw.as_ptr(),
                FfiBackendKind::Interrupt,
                &mut backend,
            )
        };
        check_adapter("open ivshmem interrupt backend", result)?;
        let backend = NonNull::new(backend)
            .ok_or_else(|| anyhow!("ivshmem_backend_open returned a null backend"))?;
        Ok(Self {
            backend,
            _device: PhantomData,
        })
    }
}

impl Drop for EventBackend<'_> {
    fn drop(&mut self) {
        // SAFETY: EventBackend owns the non-null C backend exactly once. Its
        // device borrow prevents the mapping owner from dropping first.
        unsafe {
            ivshmem_backend_close(self.backend.as_ptr());
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitResult {
    Interrupt,
    Timeout,
}

struct Device {
    raw: NonNull<FfiDevice>,
}

impl Device {
    fn find() -> Result<Self> {
        let mut device = ptr::null_mut();
        // SAFETY: NULL requests the adapter's verified device auto-discovery,
        // and `device` is a valid initialized output slot.
        let result = unsafe { ivshmem_find_device(ptr::null(), &mut device) };
        check_adapter("discover ivshmem device", result)?;
        let raw = NonNull::new(device)
            .ok_or_else(|| anyhow!("ivshmem_find_device returned a null device"))?;
        Ok(Self { raw })
    }

    fn enable(&self) -> Result<()> {
        // SAFETY: `raw` is a live, uniquely owned device handle.
        let result = unsafe { ivshmem_enable_device(self.raw.as_ptr()) };
        check_adapter("enable ivshmem PCI memory decoding", result)
    }

    fn map_bar(&self, bar: u8) -> Result<Mapping> {
        let mut pointer = ptr::null_mut();
        let mut len = 0;
        // SAFETY: `raw` is live and both output pointers are valid.
        let result = unsafe { ivshmem_map_bar(self.raw.as_ptr(), bar, &mut pointer, &mut len) };
        check_adapter("map ivshmem BAR", result)?;
        let pointer = NonNull::new(pointer.cast::<u8>())
            .ok_or_else(|| anyhow!("ivshmem BAR{bar} mapping returned a null pointer"))?;
        if len == 0 {
            bail!("ivshmem BAR{bar} mapping returned a zero length");
        }
        Ok(Mapping { pointer, len })
    }

    fn read_reg32(&self, offset: usize) -> u32 {
        // SAFETY: the device owns a mapped BAR0 register page for its whole
        // lifetime, and the fixed offsets used here are aligned and in range.
        unsafe { ivshmem_read_reg32(self.raw.as_ptr(), offset as u32) }
    }

    fn transport_features(&self) -> u32 {
        // SAFETY: the handle is live and discovery copied this word only after
        // validating the complete AxVisor transport capability.
        unsafe { ivshmem_transport_features(self.raw.as_ptr()) }
    }

    fn bar2_is_write_back(&self) -> bool {
        // SAFETY: the handle is live. The query reads the BAR2 transport
        // snapshot already resolved during discovery and retains no pointer.
        unsafe { ivshmem_bar2_is_write_back(self.raw.as_ptr()) != 0 }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: Device owns this non-null C handle exactly once. Session
        // phantom borrows and lane leases keep the enclosing Arc alive first.
        unsafe {
            ivshmem_device_close(self.raw.as_ptr());
        }
    }
}

struct Mapping {
    pointer: NonNull<u8>,
    len: usize,
}

struct WriterLock {
    _file: File,
}

impl WriterLock {
    fn acquire() -> Result<Self> {
        let path = Path::new(WRITER_LOCK_PATH);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("failed to open ivshmem writer lock {}", path.display()))?;
        if !file
            .metadata()
            .with_context(|| format!("failed to inspect ivshmem writer lock {}", path.display()))?
            .file_type()
            .is_file()
        {
            bail!(
                "ivshmem writer lock {} is not a regular file",
                path.display()
            );
        }

        // SAFETY: `file` owns a valid descriptor and flock only changes the
        // open-file-description lock state.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
            ) {
                return Err(WriterLockBusy.into());
            }
            return Err(error)
                .with_context(|| format!("failed to lock ivshmem writer file {}", path.display()));
        }
        Ok(Self { _file: file })
    }
}

#[derive(Debug)]
pub(crate) struct AdapterError {
    operation: &'static str,
    code: c_int,
}

impl AdapterError {
    const fn new(operation: &'static str, code: c_int) -> Self {
        Self { operation, code }
    }

    pub(crate) const fn code(&self) -> c_int {
        self.code
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: the adapter returns a process-static C string for every
        // integer value, including unknown errors.
        let pointer = unsafe { ivshmem_strerror(self.code) };
        if pointer.is_null() {
            return write!(
                formatter,
                "{} failed with adapter error {}",
                self.operation, self.code
            );
        }
        // SAFETY: the non-null pointer is the adapter's static NUL-terminated
        // error string and is not retained beyond this formatting operation.
        let message = unsafe { CStr::from_ptr(pointer) }.to_string_lossy();
        write!(
            formatter,
            "{} failed ({}): {message}",
            self.operation, self.code
        )
    }
}

impl std::error::Error for AdapterError {}

#[derive(Debug)]
pub(crate) struct WriterLockBusy;

impl fmt::Display for WriterLockBusy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("another Linux process owns the ivshmem writer lock")
    }
}

impl std::error::Error for WriterLockBusy {}

#[derive(Debug)]
pub(crate) struct UnsupportedProfile;

impl fmt::Display for UnsupportedProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the ivshmem profile does not support that message API")
    }
}

impl std::error::Error for UnsupportedProfile {}

#[derive(Debug)]
pub(crate) struct PeerSelectionRequired;

impl fmt::Display for PeerSelectionRequired {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the message-lane profile requires an explicit peer")
    }
}

impl std::error::Error for PeerSelectionRequired {}

#[derive(Debug)]
pub(crate) struct InvalidPeer;

impl fmt::Display for InvalidPeer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the ivshmem peer is unknown or is the local guest")
    }
}

impl std::error::Error for InvalidPeer {}

#[derive(Debug)]
pub(crate) struct LaneBusy {
    pub(crate) peer: u32,
}

impl fmt::Display for LaneBusy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "another handle already owns ivshmem lane {}",
            self.peer
        )
    }
}

impl std::error::Error for LaneBusy {}

fn check_adapter(operation: &'static str, code: c_int) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(AdapterError::new(operation, code).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SimulatedRegisterStorage {
        bytes: [u8; REGISTER_PAGE_SIZE],
        writes: Vec<(u32, u32)>,
    }

    struct RecordingRegisterBackend {
        storage: Arc<Mutex<SimulatedRegisterStorage>>,
    }

    impl RegisterBackend for RecordingRegisterBackend {
        fn observe_peer_epoch(&self, _peer_id: u16) -> Result<u64> {
            Ok(0)
        }

        fn write_reg32(&self, offset: u32, value: u32) {
            let byte_offset = usize::try_from(offset).expect("register offset fits usize");
            let end = byte_offset + mem::size_of::<u32>();
            assert!(byte_offset.is_multiple_of(mem::align_of::<u32>()));
            assert!(end <= REGISTER_PAGE_SIZE);

            let mut storage = self
                .storage
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            storage.bytes[byte_offset..end].copy_from_slice(&value.to_ne_bytes());
            storage.writes.push((offset, value));
        }
    }

    fn registers_for_test<'a>(
        notify: Arc<ConnectionNotify>,
        remote_peer_id: u16,
        register_lock: &'a Mutex<()>,
    ) -> (
        Registers<'a, RecordingRegisterBackend>,
        Arc<Mutex<SimulatedRegisterStorage>>,
    ) {
        let storage = Arc::new(Mutex::new(SimulatedRegisterStorage {
            bytes: [0; REGISTER_PAGE_SIZE],
            writes: Vec::new(),
        }));
        let registers = Registers {
            backend: RecordingRegisterBackend {
                storage: Arc::clone(&storage),
            },
            len: REGISTER_PAGE_SIZE,
            max_peers: 3,
            local_peer_id: 0,
            remote_peer_id,
            register_lock,
            notify,
        };
        (registers, storage)
    }

    fn assert_doorbell_ring(storage: &Arc<Mutex<SimulatedRegisterStorage>>, remote_peer_id: u16) {
        let expected = (u32::from(remote_peer_id) << 16) | u32::from(DOORBELL_VECTOR);
        let storage = storage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(storage.writes, vec![(REGISTER_DOORBELL as u32, expected)]);
        assert_eq!(
            &storage.bytes[REGISTER_DOORBELL..REGISTER_DOORBELL + mem::size_of::<u32>()],
            &expected.to_ne_bytes()
        );
    }

    #[test]
    fn feature_word_selects_only_explicit_multi_peer_profiles() {
        assert!(matches!(
            MessageProfile::from_metadata(IVSHMEM_PCI_FEATURE_MESSAGE_LANES & !1, 2, 0x7000),
            Err(error) if error.is::<UnsupportedProfile>()
        ));
        assert!(matches!(
            MessageProfile::from_metadata(0, 3, 0x5000),
            Err(error) if error.is::<UnsupportedProfile>()
        ));
        assert!(matches!(
            MessageProfile::from_metadata(0, 2, 0x7000),
            Ok(MessageProfile::LegacyPair)
        ));
        assert!(matches!(
            MessageProfile::from_metadata(IVSHMEM_PCI_FEATURE_MESSAGE_LANES, 3, 0x6000),
            Ok(MessageProfile::MessageLanes(_))
        ));
    }

    #[test]
    fn lane_leases_reject_a_second_handle_for_the_same_peer() {
        let mut leases = LaneLeases::new();
        leases.claim(1).unwrap();
        assert!(leases.claim(1).unwrap_err().is::<LaneBusy>());
        leases.release(1);
        leases.claim(1).unwrap();
    }

    #[test]
    fn default_connection_writes_the_peer_doorbell() {
        let register_lock = Mutex::new(());
        let (registers, storage) =
            registers_for_test(Arc::new(ConnectionNotify::new()), 1, &register_lock);

        registers.ring_peer().unwrap();

        assert_doorbell_ring(&storage, 1);
    }

    #[test]
    fn silent_connection_skips_doorbell_access_until_reenabled() {
        let register_lock = Mutex::new(());
        let notify = Arc::new(ConnectionNotify::new());
        let (registers, storage) = registers_for_test(Arc::clone(&notify), 1, &register_lock);

        notify.set(false);
        registers.ring_peer().unwrap();
        {
            let storage = storage
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(storage.writes.is_empty());
            assert!(storage.bytes.iter().all(|byte| *byte == 0));
        }

        notify.set(true);
        registers.ring_peer().unwrap();
        assert_doorbell_ring(&storage, 1);
    }

    #[test]
    fn connection_notification_switches_are_independent() {
        let first_lock = Mutex::new(());
        let second_lock = Mutex::new(());
        let first_notify = Arc::new(ConnectionNotify::new());
        let second_notify = Arc::new(ConnectionNotify::new());
        let (first, first_storage) = registers_for_test(Arc::clone(&first_notify), 1, &first_lock);
        let (second, second_storage) =
            registers_for_test(Arc::clone(&second_notify), 2, &second_lock);

        first_notify.set(false);
        first.ring_peer().unwrap();
        second.ring_peer().unwrap();

        assert!(
            first_storage
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .writes
                .is_empty()
        );
        assert_doorbell_ring(&second_storage, 2);

        first_notify.set(true);
        first.ring_peer().unwrap();
        assert_doorbell_ring(&first_storage, 1);
    }
}
