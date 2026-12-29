// The firmware artifact is a freestanding static library, so `no_std` applies
// to the bare-metal target only. Host-side `cargo clippy` type-checks the same
// sources with `std` because a freestanding definition cannot expose a panic
// handler to a host profile that links the unwinding runtime.
#![cfg_attr(target_os = "none", no_std)]

//! Private Rust implementation of the TGOSKits Zephyr ivshmem Message V1
//! device interface.
//!
//! Message encoding, incarnation handling, and slot ownership stay in
//! `axivshmem`. The C backend only supplies permanent PCI/MMU mappings, MSI-X
//! notification, raw epoch loads, and Zephyr synchronization primitives.

use core::{
    cell::UnsafeCell,
    ffi::{c_int, c_void},
    ptr, slice,
};

use axivshmem::{
    IVSHMEM_LANE_MAX_PEERS, IVSHMEM_LANE_PAYLOAD_OFFSET, IVSHMEM_MESSAGE_CHANNEL_SIZE,
    IvshmemFeatures, IvshmemLaneLayout, IvshmemMessageError, IvshmemMessagePort,
    IvshmemMessageReceiver, IvshmemMessageSender, IvshmemMessageTransferError, IvshmemPayloadError,
    IvshmemPayloadMetadata, IvshmemSessionState, PeerEpochTracker,
};

const EIO: c_int = 5;
const EAGAIN: c_int = 11;
const EBUSY: c_int = 16;
const ENODEV: c_int = 19;
const EINVAL: c_int = 22;
const ENOSPC: c_int = 28;
const EPIPE: c_int = 32;
const EOVERFLOW: c_int = 75;
const EDESTADDRREQ: c_int = 89;
const EMSGSIZE: c_int = 90;
const EOPNOTSUPP: c_int = 95;

const MAX_RECORD_BYTES: usize = 48;
const MAX_TIMEOUT_MS: i32 = 60_000;
const MAX_PEERS: usize = IVSHMEM_LANE_MAX_PEERS as usize;
/// The channel is one 256-byte header plus 31 256-byte slots, exactly two pages.
const MESSAGE_CHANNEL_BYTES: usize = IVSHMEM_MESSAGE_CHANNEL_SIZE;
const PAGE_SIZE: usize = 0x1000;
const EVENT_WAIT_SLICE_MS: i32 = 1;
const MIN_LANE_PEERS: u32 = 3;

type SharedWriteFn = unsafe extern "C" fn(*mut c_void, usize, *mut c_void);
type SharedReadFn = unsafe extern "C" fn(*const c_void, usize, *mut c_void);

#[repr(C)]
#[derive(Clone, Copy)]
struct PlatformView {
    local_output: usize,
    peer_output: usize,
    local_epoch: usize,
    peer_epoch: usize,
    lane_size: usize,
    output_size: usize,
    max_peers: u32,
}

impl PlatformView {
    const fn empty() -> Self {
        Self {
            local_output: 0,
            peer_output: 0,
            local_epoch: 0,
            peer_epoch: 0,
            lane_size: 0,
            output_size: 0,
            max_peers: 0,
        }
    }
}

/// Copy CPU-owned Normal RAM payload bytes.
///
/// # Safety
///
/// When `len` is nonzero, `source` must point to `len` readable bytes and
/// `destination` to `len` writable bytes in CPU-owned Normal RAM. Both ranges
/// must remain valid for the duration of the call, without concurrent access
/// except by this copy.
unsafe fn copy_payload_bytes(source: *const u8, destination: *mut u8, len: usize) {
    if len == 0 {
        return;
    }

    if source.addr().abs_diff(destination.addr()) >= len {
        // SAFETY: the caller provides two valid byte ranges of `len`, and their
        // starting addresses differ by at least `len`, so they do not overlap.
        unsafe { ptr::copy_nonoverlapping(source, destination, len) };
    } else {
        // SAFETY: the caller provides two valid byte ranges of `len`; the
        // overlapping copy preserves the previous application-buffer semantics.
        unsafe { ptr::copy(source, destination, len) };
    }
}

unsafe extern "C" {
    fn tgos_ivshmem_backend_lock() -> c_int;
    fn tgos_ivshmem_backend_unlock();
    fn tgos_ivshmem_backend_device_info(local: *mut u16, max_peers: *mut u16) -> c_int;
    fn tgos_ivshmem_backend_prepare_peer(target_peer: u16, view: *mut PlatformView) -> c_int;
    fn tgos_ivshmem_backend_legacy_peer(target_peer: *mut u16) -> c_int;
    fn tgos_ivshmem_backend_enable_interrupts() -> c_int;
    fn tgos_ivshmem_backend_disable_interrupts();
    fn tgos_ivshmem_backend_reset_event();
    fn tgos_ivshmem_backend_take_events();
    fn tgos_ivshmem_backend_wait_event(timeout_ms: i32) -> c_int;
    fn tgos_ivshmem_backend_now_ms() -> i64;
    fn tgos_ivshmem_backend_epochs(target_peer: u16, local: *mut u64, peer: *mut u64) -> c_int;
    fn tgos_ivshmem_backend_ring_peer(target_peer: u16) -> c_int;
    /// Reached only from the freestanding panic handler below.
    #[cfg(target_os = "none")]
    fn tgos_ivshmem_backend_abort() -> !;
}

struct Session {
    target_peer: u16,
    view: PlatformView,
    port: Option<IvshmemMessagePort<'static>>,
    endpoints: Option<(
        IvshmemMessageSender<'static>,
        IvshmemMessageReceiver<'static>,
    )>,
    previous_session: Option<IvshmemSessionState>,
    local_epoch: u64,
    peer_epoch: Option<PeerEpochTracker>,
    peer_online: bool,
    lost: bool,
    /// Peer notifications, including the endpoint event registers, are on
    /// until the application switches this session silent.
    notify: bool,
}

#[derive(Clone, Copy)]
struct SharedWriteReservation {
    pointer: *mut u8,
    metadata: IvshmemPayloadMetadata,
}

#[derive(Clone, Copy)]
struct SharedReadReservation {
    pointer: *const u8,
    metadata: IvshmemPayloadMetadata,
}

/// Writes the peer doorbell unless this session asked for silent polling.
///
/// Every doorbell in this module goes through here, so a session whose
/// notifications are off performs no BAR0 write at all while it transfers
/// records: the shared rings are its only progress channel.
fn ring_peer(target_peer: u16, notify: bool) -> c_int {
    if !notify {
        return 0;
    }
    // SAFETY: the caller passes the peer of a live, validated session.
    unsafe { tgos_ivshmem_backend_ring_peer(target_peer) }
}

impl Session {
    fn check_epochs(&mut self) -> c_int {
        if self.lost {
            return -EPIPE;
        }

        let mut local = 0;
        let mut peer = 0;
        // SAFETY: both output pointers reference initialized locals, and the
        // backend only writes one u64 through each valid pointer.
        let result =
            unsafe { tgos_ivshmem_backend_epochs(self.target_peer, &mut local, &mut peer) };
        if result < 0 {
            return self.lose();
        }
        if local != self.local_epoch {
            // Host-published epochs are terminal evidence for this handle:
            // `lost` remains set and every later operation returns EPIPE
            // until close() releases the session generation.
            return self.lose();
        }
        if peer == 0 {
            self.peer_online = false;
            return 0;
        }
        self.peer_online = true;
        let Some(tracker) = self.peer_epoch.as_mut() else {
            self.peer_epoch = Some(PeerEpochTracker::new(peer));
            return 0;
        };
        if tracker.observe(peer) {
            0
        } else {
            self.lose()
        }
    }

    fn advance(&mut self) -> c_int {
        let result = self.check_epochs();
        if result != 0 {
            return result;
        }
        if !self.peer_online {
            return -EAGAIN;
        }

        if self.endpoints.is_some() {
            let state = self.port.as_mut().map(|port| port.session_state());
            let Some(state) = state else {
                return self.lose();
            };
            return match state {
                Ok(IvshmemSessionState::Ready { .. }) => 0,
                _ => self.lose(),
            };
        }

        let next = self.port.as_mut().map(|port| port.poll_handshake());
        let Some(next) = next else {
            return self.lose();
        };

        match next {
            // A peer that owns a slot may not have started its Message V1
            // session yet, leaving a zero-filled peer lane. Wait for it to
            // publish a supported header instead of closing this handle.
            Err(IvshmemMessageError::UnsupportedLayout { .. }) => -EAGAIN,
            Ok(state) if peer_session_regressed(self.previous_session, state) => self.lose(),
            Ok(state @ IvshmemSessionState::Ready { .. }) => {
                self.previous_session = Some(state);
                let endpoints = self.port.as_mut().map(|port| port.try_connect());
                let Some(endpoints) = endpoints else {
                    return self.lose();
                };
                match endpoints {
                    Ok(endpoints) => self.endpoints = Some(endpoints.into_parts()),
                    Err(_) => return self.lose(),
                }
                if ring_peer(self.target_peer, self.notify) < 0 {
                    return self.lose();
                }
                0
            }
            Ok(
                state @ (IvshmemSessionState::WaitingForPeer { .. }
                | IvshmemSessionState::WaitingForPeerAcknowledgement { .. }),
            ) => {
                let progressed = self.previous_session != Some(state);
                self.previous_session = Some(state);
                if progressed && ring_peer(self.target_peer, self.notify) < 0 {
                    return self.lose();
                }
                -EAGAIN
            }
            // A rebuilt or corrupted backing ends this generation for good:
            // the caller must close and reopen instead of polling again.
            Ok(IvshmemSessionState::SessionLost { .. }) => self.lose(),
            Ok(_) | Err(_) => self.lose(),
        }
    }

    fn lose(&mut self) -> c_int {
        if self.lost {
            return -EPIPE;
        }
        self.lost = true;
        self.endpoints = None;
        if let Some(mut port) = self.port.take() {
            // SAFETY: all endpoints derived from this port were dropped just
            // above, and the public API mutex makes this the sole local
            // protocol access for this session generation.
            unsafe { port.invalidate_session() };
            let _ = ring_peer(self.target_peer, self.notify);
        }
        -EPIPE
    }

    fn shutdown(&mut self) {
        self.lost = true;
        self.endpoints = None;
        if let Some(mut port) = self.port.take() {
            // SAFETY: endpoints are dropped above and the public API mutex
            // excludes every other local access to this output section.
            unsafe { port.invalidate_session() };
            let _ = ring_peer(self.target_peer, self.notify);
        }
    }

    fn send_step(&mut self, input: &[u8], started: &mut bool) -> SendStep {
        let result = self.advance();
        if result == -EAGAIN {
            return SendStep::Wait;
        }
        if result != 0 {
            return SendStep::Immediate(result);
        }

        let Some((sender, _)) = self.endpoints.as_mut() else {
            return SendStep::Immediate(self.lose());
        };
        if !*started && sender.available_slots() == 0 {
            return SendStep::Wait;
        }
        if !*started {
            if sender.start_message(input.len() as u64).is_err() {
                return SendStep::Immediate(self.lose());
            }
            *started = true;
        }

        match sender.try_write(input) {
            Ok(progress) if progress.is_complete() && progress.consumed() == input.len() => {
                if ring_peer(self.target_peer, self.notify) < 0 {
                    return SendStep::Immediate(self.lose());
                }
                SendStep::Complete
            }
            Ok(_) | Err(IvshmemMessageTransferError::SlotFull) => SendStep::Wait,
            Err(_) => SendStep::Immediate(self.lose()),
        }
    }

    fn receive_step(
        &mut self,
        data: *mut u8,
        cap: usize,
        minimum_record_bytes: usize,
    ) -> ReceiveStep {
        let result = self.advance();
        if result == -EAGAIN {
            return ReceiveStep::Wait;
        }
        if result != 0 {
            return ReceiveStep::Immediate(result);
        }

        let Some((_, receiver)) = self.endpoints.as_mut() else {
            return ReceiveStep::Immediate(self.lose());
        };
        match receiver.complete_message_available() {
            Ok(false) => ReceiveStep::Wait,
            Ok(true) => match receiver.peek_message_meta() {
                Ok(Some(meta)) => match usize::try_from(meta.len()) {
                    Err(_) => ReceiveStep::Immediate(self.lose()),
                    Ok(length) if length < minimum_record_bytes => {
                        ReceiveStep::Immediate(-EMSGSIZE)
                    }
                    Ok(length) if length > MAX_RECORD_BYTES => ReceiveStep::Immediate(-EMSGSIZE),
                    Ok(length) if length > cap => ReceiveStep::Immediate(-ENOSPC),
                    Ok(length) => {
                        let output = if length == 0 {
                            // SAFETY: a zero-length slice may use the
                            // canonical dangling pointer.
                            unsafe {
                                slice::from_raw_parts_mut(
                                    ptr::NonNull::<u8>::dangling().as_ptr(),
                                    0,
                                )
                            }
                        } else {
                            // SAFETY: the caller owns `cap` accessible bytes at
                            // `data`, and 0 < length <= cap.
                            unsafe { slice::from_raw_parts_mut(data, length) }
                        };
                        match receiver.try_read(output) {
                            Ok(progress)
                                if progress.is_complete() && progress.written() == length =>
                            {
                                if ring_peer(self.target_peer, self.notify) < 0 {
                                    ReceiveStep::Immediate(self.lose())
                                } else {
                                    ReceiveStep::Complete(length)
                                }
                            }
                            Err(IvshmemMessageTransferError::BufferTooSmall { .. }) => {
                                ReceiveStep::Immediate(-ENOSPC)
                            }
                            Ok(_) | Err(_) => ReceiveStep::Immediate(self.lose()),
                        }
                    }
                },
                Ok(None) => ReceiveStep::Wait,
                Err(_) => ReceiveStep::Immediate(self.lose()),
            },
            Err(_) => ReceiveStep::Immediate(self.lose()),
        }
    }

    fn payload_capacity(&mut self) -> usize {
        if self.check_epochs() != 0 {
            return 0;
        }
        self.view
            .lane_size
            .saturating_sub(IVSHMEM_LANE_PAYLOAD_OFFSET)
    }

    fn write_payload(&mut self, offset: usize, data: *const u8, len: usize) -> c_int {
        let capacity = self.payload_capacity();
        let Some(end) = offset.checked_add(len) else {
            return -EOVERFLOW;
        };
        if end > capacity {
            return -ENOSPC;
        }
        if len != 0 && data.is_null() {
            return -EINVAL;
        }

        let Some(payload_start) = self
            .view
            .local_output
            .checked_add(IVSHMEM_LANE_PAYLOAD_OFFSET)
        else {
            return -EOVERFLOW;
        };
        let Some(destination) = payload_start.checked_add(offset) else {
            return -EOVERFLOW;
        };
        // SAFETY: the backend exposed an output-sized writable mapping at
        // `local_output`. The checked application range ends inside the payload
        // subrange at `IVSHMEM_LANE_PAYLOAD_OFFSET`, so the destination is within the
        // mapping. The caller-provided input satisfies the source contract.
        unsafe { copy_payload_bytes(data, destination as *mut u8, len) };

        self.check_epochs()
    }

    fn read_payload(&mut self, offset: usize, data: *mut u8, len: usize) -> c_int {
        let capacity = self.payload_capacity();
        let Some(end) = offset.checked_add(len) else {
            return -EOVERFLOW;
        };
        if end > capacity {
            return -ENOSPC;
        }
        if len != 0 && data.is_null() {
            return -EINVAL;
        }

        let Some(payload_start) = self
            .view
            .peer_output
            .checked_add(IVSHMEM_LANE_PAYLOAD_OFFSET)
        else {
            return -EOVERFLOW;
        };
        let Some(source) = payload_start.checked_add(offset) else {
            return -EOVERFLOW;
        };
        // SAFETY: `peer_output` starts a read-only mapping of `output_size`
        // bytes. The checked application range ends inside the payload subrange
        // at `IVSHMEM_LANE_PAYLOAD_OFFSET`, so the source is within that mapping, and the
        // caller owns `len` output bytes.
        unsafe { copy_payload_bytes(source as *const u8, data, len) };

        self.check_epochs()
    }

    fn shared_write_step(&mut self, offset: u32, len: u32) -> SharedWriteStep {
        let result = self.advance();
        if result == -EAGAIN {
            return SharedWriteStep::Wait;
        }
        if result != 0 {
            return SharedWriteStep::Immediate(result);
        }

        let Some(port) = self.port.as_mut() else {
            return SharedWriteStep::Immediate(self.lose());
        };
        let payload = match port.open_payload_session() {
            Ok(payload) => payload,
            Err(error) => {
                return SharedWriteStep::Immediate(map_payload_error(error));
            }
        };
        let range_result = validate_shared_range(offset, len, payload.available_len());
        if range_result != 0 {
            return SharedWriteStep::Immediate(range_result);
        }
        match payload.has_send_credit(port) {
            Ok(true) => {}
            Ok(false) => return SharedWriteStep::Wait,
            Err(error) => {
                return SharedWriteStep::Immediate(map_payload_error(error));
            }
        }

        let mut writer = match payload.publish_payload(port, offset, len) {
            Ok(writer) => writer,
            Err(error) => {
                return SharedWriteStep::Immediate(map_payload_error(error));
            }
        };
        // SAFETY: the writer owns a checked, nonzero range in the local shared
        // window. The C callback receives this raw pointer outside the backend
        // mutex and may use it only until it returns. The same-handle caller
        // serialization contract prevents another operation on this lane.
        let pointer = unsafe { writer.as_mut_ptr() };
        let metadata = writer.metadata();
        SharedWriteStep::Reserved(SharedWriteReservation { pointer, metadata })
    }

    fn commit_shared_write(&mut self, reservation: SharedWriteReservation) -> c_int {
        let result = self.advance();
        if result != 0 {
            return result;
        }

        let Some(port) = self.port.as_mut() else {
            return self.lose();
        };
        let payload = match port.open_payload_session() {
            Ok(payload) => payload,
            Err(error) => {
                return map_payload_error(error);
            }
        };
        let mut writer = match payload.publish_payload(
            port,
            reservation.metadata.descriptor().offset(),
            reservation.metadata.descriptor().len(),
        ) {
            Ok(writer) => writer,
            Err(error) => {
                return map_payload_error(error);
            }
        };
        if writer.metadata() != reservation.metadata
            || unsafe { writer.as_mut_ptr() } != reservation.pointer
        {
            return self.lose();
        }
        if let Err(error) = writer.commit() {
            return map_payload_error(error);
        }
        if ring_peer(self.target_peer, self.notify) < 0 {
            return self.lose();
        }
        0
    }

    fn shared_read_step(&mut self) -> SharedReadStep {
        let result = self.advance();
        if result == -EAGAIN {
            return SharedReadStep::Wait;
        }
        if result != 0 {
            return SharedReadStep::Immediate(result);
        }

        let Some(port) = self.port.as_mut() else {
            return SharedReadStep::Immediate(self.lose());
        };
        let payload = match port.open_payload_session() {
            Ok(payload) => payload,
            Err(error) => {
                return SharedReadStep::Immediate(map_payload_error(error));
            }
        };
        let Some(view) = (match payload.poll_payload(port) {
            Ok(view) => view,
            Err(error) => {
                return SharedReadStep::Immediate(map_payload_error(error));
            }
        }) else {
            return SharedReadStep::Wait;
        };
        // SAFETY: poll_payload validated the descriptor against the live peer
        // window. The view is dropped before the callback and the same-handle
        // serialization contract prevents another lane operation.
        let pointer = unsafe { view.as_ptr() };
        let metadata = view.metadata();
        SharedReadStep::Reserved(SharedReadReservation { pointer, metadata })
    }

    fn release_shared_read(&mut self, reservation: SharedReadReservation) -> c_int {
        let result = self.advance();
        if result != 0 {
            return result;
        }

        let Some(port) = self.port.as_mut() else {
            return self.lose();
        };
        let payload = match port.open_payload_session() {
            Ok(payload) => payload,
            Err(error) => {
                return map_payload_error(error);
            }
        };
        let Some(view) = (match payload.poll_payload(port) {
            Ok(view) => view,
            Err(error) => {
                return map_payload_error(error);
            }
        }) else {
            return self.lose();
        };
        if view.metadata() != reservation.metadata
            || unsafe { view.as_ptr() } != reservation.pointer
        {
            return self.lose();
        }
        if let Err(error) = payload.release_payload(port, view) {
            return map_payload_error(error);
        }
        if ring_peer(self.target_peer, self.notify) < 0 {
            return self.lose();
        }
        0
    }
}

enum SendStep {
    Wait,
    Complete,
    Immediate(c_int),
}

enum ReceiveStep {
    Wait,
    Complete(usize),
    Immediate(c_int),
}

enum SharedWriteStep {
    Wait,
    Reserved(SharedWriteReservation),
    Immediate(c_int),
}

enum SharedReadStep {
    Wait,
    Reserved(SharedReadReservation),
    Immediate(c_int),
}

fn map_payload_error(error: IvshmemPayloadError) -> c_int {
    match error {
        IvshmemPayloadError::Busy { .. } => -EAGAIN,
        IvshmemPayloadError::FeatureNotNegotiated | IvshmemPayloadError::WindowTooSmall { .. } => {
            -EOPNOTSUPP
        }
        IvshmemPayloadError::Descriptor(_) | IvshmemPayloadError::AddressOverflow => -EINVAL,
        IvshmemPayloadError::OutOfBounds { .. } => -EINVAL,
        IvshmemPayloadError::Message(_)
        | IvshmemPayloadError::NotReady { .. }
        | IvshmemPayloadError::SessionChanged
        | IvshmemPayloadError::SequenceExhausted { .. }
        | IvshmemPayloadError::InvalidSequence { .. }
        | IvshmemPayloadError::StaleToken => -EPIPE,
    }
}

fn validate_shared_range(offset: u32, len: u32, available: usize) -> c_int {
    if len == 0 {
        return -EINVAL;
    }
    let end = u64::from(offset) + u64::from(len);
    let Ok(end) = usize::try_from(end) else {
        return -EINVAL;
    };
    if end > available { -EINVAL } else { 0 }
}

struct GlobalState(UnsafeCell<[Option<Session>; MAX_PEERS]>);

// SAFETY: every access to a session slot occurs while the backend mutex is
// held. Operations release that mutex before waiting, but only one handle may
// operate on a given slot and each slot owns a distinct peer lane.
unsafe impl Sync for GlobalState {}

static STATE: GlobalState = GlobalState(UnsafeCell::new([const { None }; MAX_PEERS]));

fn peer_session_regressed(
    previous: Option<IvshmemSessionState>,
    next: IvshmemSessionState,
) -> bool {
    let Some(IvshmemSessionState::WaitingForPeerAcknowledgement {
        peer: previous_peer,
        ..
    }) = previous
    else {
        return false;
    };

    match next {
        IvshmemSessionState::WaitingForPeer { .. } => true,
        IvshmemSessionState::WaitingForPeerAcknowledgement { peer, .. } => peer != previous_peer,
        _ => false,
    }
}

fn deadline_from(timeout_ms: i32) -> Option<i64> {
    if timeout_ms < 0 {
        None
    } else {
        let now = unsafe { tgos_ivshmem_backend_now_ms() };
        Some(now.saturating_add(i64::from(timeout_ms)))
    }
}

/// Waits one slice for endpoint progress.
///
/// A notifying session blocks on the endpoint event semaphore and drains the
/// event status registers afterwards. A silent session has no interrupt path:
/// both the wait and the event drain are skipped, so only the deadline is
/// rechecked and the caller keeps spinning on the shared rings.
fn wait_for_event(notify: bool, deadline: Option<i64>) -> c_int {
    if !notify {
        return match deadline {
            None => 0,
            Some(deadline) => {
                let now = unsafe { tgos_ivshmem_backend_now_ms() };
                if now >= deadline { -EAGAIN } else { 0 }
            }
        };
    }

    let timeout_ms = match deadline {
        None => EVENT_WAIT_SLICE_MS,
        Some(deadline) => {
            let now = unsafe { tgos_ivshmem_backend_now_ms() };
            if now >= deadline {
                return -EAGAIN;
            }
            (deadline - now).min(i64::from(EVENT_WAIT_SLICE_MS)) as i32
        }
    };

    let result = unsafe { tgos_ivshmem_backend_wait_event(timeout_ms) };
    if result == 0 {
        unsafe { tgos_ivshmem_backend_take_events() };
    }
    if result == 0 || result == -EAGAIN {
        0
    } else {
        -EIO
    }
}

/// Reports whether the selected session still asks for peer notifications.
///
/// A missing session keeps the historical notification behaviour; the
/// operation that follows reports the session error itself.
fn session_notify(target_peer: u16) -> bool {
    with_session_mut(target_peer, |session| session.notify).unwrap_or(true)
}

/// Drains the endpoint event status for a notifying session and reports that
/// session's notification mode.
///
/// A silent session skips the drain entirely: it never reads the BAR0 event
/// status register and never writes its write-one-to-clear bits, because no
/// doorbell or epoch event is expected to be pending for it.
fn take_events_on(target_peer: u16) -> bool {
    with_session_mut(target_peer, |session| {
        if session.notify {
            // SAFETY: the backend mutex is held and the endpoint is prepared.
            unsafe { tgos_ivshmem_backend_take_events() };
        }
        session.notify
    })
    .unwrap_or(true)
}

fn abort_unsent(session: &mut Session) {
    let result = match session.endpoints.as_mut() {
        Some((sender, _)) => sender.try_abort(),
        None => return,
    };
    if matches!(
        result,
        Err(IvshmemMessageTransferError::SessionLost)
            | Err(IvshmemMessageTransferError::CursorOutOfRange { .. })
    ) {
        let _ = session.lose();
    }
}

fn validate_view(view: &PlatformView) -> c_int {
    if view.local_output == 0
        || view.peer_output == 0
        || view.local_epoch == 0
        || view.peer_epoch == 0
    {
        return -ENODEV;
    }
    if view.lane_size < MESSAGE_CHANNEL_BYTES
        || !view.lane_size.is_multiple_of(PAGE_SIZE)
        || view.output_size < view.lane_size
        || !view.output_size.is_multiple_of(PAGE_SIZE)
        || !(2..=IVSHMEM_LANE_MAX_PEERS).contains(&view.max_peers)
        || !view.local_output.is_multiple_of(PAGE_SIZE)
        || !view.peer_output.is_multiple_of(PAGE_SIZE)
        || !view.local_epoch.is_multiple_of(8)
        || !view.peer_epoch.is_multiple_of(8)
    {
        return -EINVAL;
    }
    let output_distance = view.local_output.abs_diff(view.peer_output);
    if output_distance < view.lane_size {
        return -EINVAL;
    }
    0
}

struct ApiGuard;

impl ApiGuard {
    fn lock() -> Result<Self, c_int> {
        let result = unsafe { tgos_ivshmem_backend_lock() };
        if result == 0 { Ok(Self) } else { Err(result) }
    }
}

impl Drop for ApiGuard {
    fn drop(&mut self) {
        unsafe { tgos_ivshmem_backend_unlock() };
    }
}

fn with_session_mut<R>(
    target_peer: u16,
    operation: impl FnOnce(&mut Session) -> R,
) -> Result<R, c_int> {
    let _guard = ApiGuard::lock()?;
    // SAFETY: the backend mutex serializes every access to the session array.
    let slots = unsafe { &mut *STATE.0.get() };
    let Some(slot) = slots.get_mut(usize::from(target_peer)) else {
        return Err(-EINVAL);
    };
    let Some(session) = slot.as_mut() else {
        return Err(-ENODEV);
    };
    Ok(operation(session))
}

fn legacy_peer() -> Result<u16, c_int> {
    let _guard = ApiGuard::lock()?;
    let mut target = 0;
    let result = unsafe { tgos_ivshmem_backend_legacy_peer(&mut target) };
    if result == 0 { Ok(target) } else { Err(result) }
}

fn open_peer_locked(slots: &mut [Option<Session>; MAX_PEERS], target_peer: u16) -> c_int {
    let first_session = slots.iter().all(Option::is_none);
    let Some(slot) = slots.get_mut(usize::from(target_peer)) else {
        return -EINVAL;
    };
    if slot.is_some() {
        return -EBUSY;
    }

    let mut view = PlatformView::empty();
    let result = unsafe { tgos_ivshmem_backend_prepare_peer(target_peer, &mut view) };
    if result != 0 {
        return result;
    }

    let result = validate_view(&view);
    if result != 0 {
        return result;
    }

    let mut local_epoch = 0;
    let mut peer_epoch = 0;
    let result =
        unsafe { tgos_ivshmem_backend_epochs(target_peer, &mut local_epoch, &mut peer_epoch) };
    if result != 0 {
        return -EIO;
    }

    let message_lanes = view.max_peers >= MIN_LANE_PEERS;
    let requested_features = if message_lanes && view.lane_size > IVSHMEM_LANE_PAYLOAD_OFFSET {
        IvshmemFeatures::PAYLOAD_DESCRIPTOR
    } else {
        IvshmemFeatures::NONE
    };
    // SAFETY: the backend owns permanent page-aligned mappings of the selected
    // lane. The local range is writable and exclusively owned by this session,
    // while the peer range is read-only. Only an explicit multi-peer lane with
    // a nonempty payload window requests the descriptor extension.
    // `attach_lane` additionally re-derives the profile's lane stride, so a
    // whole owner output can never be attached as one lane channel.
    let attached = if message_lanes {
        let Ok(layout) = IvshmemLaneLayout::new(view.max_peers, view.output_size) else {
            return -EOPNOTSUPP;
        };
        // SAFETY: same mapping and ownership contract as the pair path below,
        // with both ranges equal to the profile lane stride.
        unsafe {
            IvshmemMessagePort::attach_lane(
                view.local_output as *mut u8,
                view.lane_size,
                view.peer_output as *const u8,
                view.lane_size,
                layout,
                requested_features,
            )
        }
    } else {
        // SAFETY: the pair profile owns its whole output section per peer.
        unsafe {
            IvshmemMessagePort::attach_with_features(
                view.local_output as *mut u8,
                view.lane_size,
                view.peer_output as *const u8,
                view.lane_size,
                requested_features,
            )
        }
    };
    let mut port: IvshmemMessagePort<'static> = match attached {
        Ok(port) => port,
        Err(_) => return -EIO,
    };

    // The header epoch is the host-owned generation of this guest's own slot,
    // so a peer that observes a rebuilt slot rejects this session even when the
    // incarnation counter restarted.
    // SAFETY: no endpoint from this output exists yet, and the public API
    // mutex excludes every other local session initializer.
    if unsafe { port.begin_session_with_epoch(local_epoch) }.is_err() {
        return -EIO;
    }

    if first_session {
        unsafe { tgos_ivshmem_backend_reset_event() };
    }
    let result = unsafe { tgos_ivshmem_backend_enable_interrupts() };
    if result != 0 {
        unsafe { port.invalidate_session() };
        let _ = ring_peer(target_peer, true);
        return result;
    }

    // The session this open publishes is always announced: notifications can
    // only be switched off once the application holds the connection.
    if ring_peer(target_peer, true) < 0 {
        unsafe { port.invalidate_session() };
        return -EIO;
    }

    *slot = Some(Session {
        target_peer,
        view,
        port: Some(port),
        endpoints: None,
        previous_session: None,
        local_epoch,
        peer_epoch: (peer_epoch != 0).then(|| PeerEpochTracker::new(peer_epoch)),
        peer_online: peer_epoch != 0,
        lost: false,
        notify: true,
    });
    0
}

/// Writes the addressable remote peer list into a caller-provided array.
///
/// # Safety
///
/// When `peers` is non-null it must address `cap` writable `u16` entries that
/// stay valid for the duration of the call, and `cap` must cover every listed
/// peer or the call returns `-ENOSPC` before writing anything.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_list_peers(peers: *mut u16, cap: usize) -> c_int {
    if peers.is_null() && cap != 0 {
        return -EINVAL;
    }

    let _guard = match ApiGuard::lock() {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    let mut local = 0;
    let mut max = 0;
    let result = unsafe { tgos_ivshmem_backend_device_info(&mut local, &mut max) };
    if result != 0 {
        return result;
    }
    if !(2..=MAX_PEERS as u16).contains(&max) {
        return -EOPNOTSUPP;
    }

    let count = usize::from(max - 1);
    if peers.is_null() {
        return count as c_int;
    }
    if cap < count {
        return -ENOSPC;
    }

    let mut written = 0;
    for peer in 0..max {
        if peer == local {
            continue;
        }
        // SAFETY: `cap >= count` writable u16 entries were provided.
        unsafe { peers.add(written).write(peer) };
        written += 1;
    }
    count as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_open_peer(peer_id: u16) -> c_int {
    let _guard = match ApiGuard::lock() {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    let mut local = 0;
    let mut max = 0;
    let result = unsafe { tgos_ivshmem_backend_device_info(&mut local, &mut max) };
    if result != 0 {
        return result;
    }
    if !(2..=MAX_PEERS as u16).contains(&max) {
        return -EOPNOTSUPP;
    }
    if peer_id >= max || peer_id == local {
        return -EINVAL;
    }

    // SAFETY: the backend mutex is held for this session-slot transaction.
    let slots = unsafe { &mut *STATE.0.get() };
    open_peer_locked(slots, peer_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_open() -> c_int {
    let _guard = match ApiGuard::lock() {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    let mut local = 0;
    let mut max = 0;
    let result = unsafe { tgos_ivshmem_backend_device_info(&mut local, &mut max) };
    if result != 0 {
        return result;
    }
    if max != 2 {
        return -EDESTADDRREQ;
    }

    // SAFETY: the backend mutex is held for this session-slot transaction.
    let slots = unsafe { &mut *STATE.0.get() };
    open_peer_locked(slots, local ^ 1)
}

fn ensure_ready(target_peer: u16, deadline: Option<i64>) -> c_int {
    let notify = session_notify(target_peer);

    loop {
        let result = match with_session_mut(target_peer, Session::advance) {
            Ok(result) => result,
            Err(error) => return error,
        };
        if result == 0 {
            return 0;
        }
        if result != -EAGAIN {
            return result;
        }

        let result = wait_for_event(notify, deadline);
        if result != 0 {
            return result;
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_wait_ready_peer(peer_id: u16, timeout_ms: i32) -> c_int {
    ensure_ready(peer_id, deadline_from(timeout_ms))
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_wait_ready(timeout_ms: i32) -> c_int {
    match legacy_peer() {
        Ok(target) => ensure_ready(target, deadline_from(timeout_ms)),
        Err(error) => error,
    }
}

fn abort_target(target_peer: u16) {
    let _ = with_session_mut(target_peer, abort_unsent);
}

fn send_on(target_peer: u16, input: &[u8], timeout_ms: i32) -> c_int {
    let deadline = deadline_from(timeout_ms);
    let notify = take_events_on(target_peer);
    let mut started = false;

    loop {
        let step = match with_session_mut(target_peer, |session| {
            session.send_step(input, &mut started)
        }) {
            Ok(step) => step,
            Err(error) => return error,
        };
        match step {
            SendStep::Complete => return 0,
            SendStep::Immediate(error) => return error,
            SendStep::Wait => {}
        }

        let result = wait_for_event(notify, deadline);
        if result != 0 {
            abort_target(target_peer);
            return result;
        }
    }
}

unsafe fn send_pointer(
    target_peer: u16,
    data: *const c_void,
    len: usize,
    timeout_ms: i32,
) -> c_int {
    if len > MAX_RECORD_BYTES {
        return -EMSGSIZE;
    }
    if len != 0 && data.is_null() {
        return -EINVAL;
    }

    let input = if len == 0 {
        // SAFETY: the canonical dangling pointer is valid for a zero-length
        // slice and is never dereferenced.
        unsafe { slice::from_raw_parts(ptr::NonNull::<u8>::dangling().as_ptr(), 0) }
    } else {
        // SAFETY: the caller provides `len <= 48` readable bytes at `data`.
        unsafe { slice::from_raw_parts(data.cast::<u8>(), len) }
    };

    send_on(target_peer, input, timeout_ms)
}

/// Sends one Message V1 record through the selected peer session.
///
/// # Safety
///
/// `peer_id` must name an open handle whose calls are serialized by the
/// caller. When `len` is nonzero, `data` must reference `len` readable bytes
/// that stay valid and immutable until this potentially blocking call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_send_peer(
    peer_id: u16,
    data: *const c_void,
    len: usize,
    timeout_ms: i32,
) -> c_int {
    unsafe { send_pointer(peer_id, data, len, timeout_ms) }
}

/// Sends one Message V1 record through the legacy pair session.
///
/// # Safety
///
/// The pair handle must be opened and every call on it serialized by the
/// caller. When `len` is nonzero, `data` must reference `len` readable bytes
/// that stay valid and immutable until this potentially blocking call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_send(
    data: *const c_void,
    len: usize,
    timeout_ms: i32,
) -> c_int {
    match legacy_peer() {
        Ok(target) => unsafe { send_pointer(target, data, len, timeout_ms) },
        Err(error) => error,
    }
}

fn receive_on(
    target_peer: u16,
    data: *mut u8,
    cap: usize,
    timeout_ms: i32,
    minimum_record_bytes: usize,
) -> c_int {
    let deadline = deadline_from(timeout_ms);
    let notify = take_events_on(target_peer);

    loop {
        let step = match with_session_mut(target_peer, |session| {
            session.receive_step(data, cap, minimum_record_bytes)
        }) {
            Ok(step) => step,
            Err(error) => return error,
        };
        match step {
            ReceiveStep::Complete(length) => return length as c_int,
            ReceiveStep::Immediate(error) => return error,
            ReceiveStep::Wait => {}
        }

        let result = wait_for_event(notify, deadline);
        if result != 0 {
            return result;
        }
    }
}

unsafe fn receive_pointer(
    target_peer: u16,
    data: *mut c_void,
    cap: usize,
    timeout_ms: i32,
    minimum_record_bytes: usize,
) -> c_int {
    if cap != 0 && data.is_null() {
        return -EINVAL;
    }
    receive_on(
        target_peer,
        data.cast::<u8>(),
        cap,
        timeout_ms,
        minimum_record_bytes,
    )
}

/// Receives one complete record from the selected peer session.
///
/// # Safety
///
/// `peer_id` must name an open handle whose calls are serialized by the
/// caller. When `cap` is nonzero, `data` must reference `cap` writable bytes
/// that stay valid until this potentially blocking call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_recv_peer(
    peer_id: u16,
    data: *mut c_void,
    cap: usize,
    timeout_ms: i32,
) -> c_int {
    unsafe { receive_pointer(peer_id, data, cap, timeout_ms, 1) }
}

/// Receives one complete record from the legacy pair session.
///
/// # Safety
///
/// The pair handle must be opened and every call on it serialized by the
/// caller. When `cap` is nonzero, `data` must reference `cap` writable bytes
/// that stay valid until this potentially blocking call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_recv(
    data: *mut c_void,
    cap: usize,
    timeout_ms: i32,
) -> c_int {
    match legacy_peer() {
        Ok(target) => unsafe { receive_pointer(target, data, cap, timeout_ms, 0) },
        Err(error) => error,
    }
}

/// Receives one record that must carry at least one payload byte.
///
/// # Safety
///
/// Same contract as [`tgos_ivshmem_recv_peer`]: the handle must be open and
/// serialized, and `data` must reference `cap` writable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_recv_record_peer(
    peer_id: u16,
    data: *mut c_void,
    cap: usize,
    timeout_ms: i32,
) -> c_int {
    if data.is_null() || cap == 0 || !(0..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return -EINVAL;
    }

    unsafe { receive_pointer(peer_id, data, cap, timeout_ms, 1) }
}

/// Receives one nonempty record from the legacy pair session.
///
/// # Safety
///
/// Same contract as [`tgos_ivshmem_recv`]: the pair handle must be open and
/// serialized, and `data` must reference `cap` writable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_recv_record(
    data: *mut c_void,
    cap: usize,
    timeout_ms: i32,
) -> c_int {
    match legacy_peer() {
        Ok(target) => unsafe { tgos_ivshmem_recv_record_peer(target, data, cap, timeout_ms) },
        Err(error) => error,
    }
}

/// Selects whether one session notifies its peer through the endpoint.
///
/// Zero makes every later send, receive, shared-payload and close operation on
/// this session skip the peer doorbell. Send, receive and shared-payload
/// operations also skip the BAR0 event status registers. The records still
/// travel through the same shared rings, so the application drives progress
/// itself with timeout_ms == 0.
///
/// Opening a session enables endpoint interrupts, so closing the last session
/// always disables them and resets the endpoint event state, even when that
/// final session was switched silent.
#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_set_notify_peer(peer_id: u16, enabled: c_int) -> c_int {
    match with_session_mut(peer_id, |session| {
        session.notify = enabled != 0;
    }) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn close_peer_locked(slots: &mut [Option<Session>; MAX_PEERS], target_peer: u16) -> c_int {
    let Some(slot) = slots.get_mut(usize::from(target_peer)) else {
        return -EINVAL;
    };
    if let Some(mut session) = slot.take() {
        session.shutdown();
    }
    // Opening any session enables endpoint interrupts. Closing the last
    // session must therefore restore the idle endpoint state even when the
    // session switched to silent polling before closing.
    if slots.iter().all(Option::is_none) {
        unsafe {
            tgos_ivshmem_backend_disable_interrupts();
            tgos_ivshmem_backend_reset_event();
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_close_peer_result(peer_id: u16) -> c_int {
    let _guard = match ApiGuard::lock() {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    // SAFETY: the backend mutex is held for the complete slot teardown.
    let slots = unsafe { &mut *STATE.0.get() };
    close_peer_locked(slots, peer_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_close_result() -> c_int {
    match legacy_peer() {
        Ok(target) => tgos_ivshmem_close_peer_result(target),
        Err(error) => error,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_close() {
    let _ = tgos_ivshmem_close_result();
}

fn payload_capacity_on(target_peer: u16) -> usize {
    with_session_mut(target_peer, Session::payload_capacity).unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_payload_capacity_peer(peer_id: u16) -> usize {
    payload_capacity_on(peer_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn tgos_ivshmem_payload_capacity() -> usize {
    match legacy_peer() {
        Ok(target) => payload_capacity_on(target),
        Err(_) => 0,
    }
}

unsafe fn write_payload_on(
    target_peer: u16,
    offset: usize,
    data: *const c_void,
    len: usize,
) -> c_int {
    if len != 0 && data.is_null() {
        return -EINVAL;
    }

    let result = ensure_ready(target_peer, Some(unsafe { tgos_ivshmem_backend_now_ms() }));
    if result != 0 {
        return result;
    }

    match with_session_mut(target_peer, |session| {
        session.write_payload(offset, data.cast::<u8>(), len)
    }) {
        Ok(result) => result,
        Err(error) => error,
    }
}

/// Copies application bytes into the selected lane's payload window.
///
/// # Safety
///
/// `peer_id` must name an open handle whose calls are serialized by the
/// caller. `offset + len` must stay inside the lane payload window, and when
/// `len` is nonzero, `data` must reference `len` readable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_write_payload_peer(
    peer_id: u16,
    offset: usize,
    data: *const c_void,
    len: usize,
) -> c_int {
    unsafe { write_payload_on(peer_id, offset, data, len) }
}

/// Copies application bytes into the legacy pair payload window.
///
/// # Safety
///
/// The pair handle must be open and serialized by the caller. `offset + len`
/// must stay inside the payload window, and when `len` is nonzero, `data` must
/// reference `len` readable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_write_payload(
    offset: usize,
    data: *const c_void,
    len: usize,
) -> c_int {
    match legacy_peer() {
        Ok(target) => unsafe { write_payload_on(target, offset, data, len) },
        Err(error) => error,
    }
}

unsafe fn read_payload_on(target_peer: u16, offset: usize, data: *mut c_void, len: usize) -> c_int {
    if len != 0 && data.is_null() {
        return -EINVAL;
    }

    let result = ensure_ready(target_peer, Some(unsafe { tgos_ivshmem_backend_now_ms() }));
    if result != 0 {
        return result;
    }

    match with_session_mut(target_peer, |session| {
        session.read_payload(offset, data.cast::<u8>(), len)
    }) {
        Ok(result) => result,
        Err(error) => error,
    }
}

/// Copies bytes from the selected peer's payload window into the caller buffer.
///
/// # Safety
///
/// `peer_id` must name an open handle whose calls are serialized by the
/// caller. `offset + len` must stay inside the lane payload window, and when
/// `len` is nonzero, `data` must reference `len` writable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_read_payload_peer(
    peer_id: u16,
    offset: usize,
    data: *mut c_void,
    len: usize,
) -> c_int {
    unsafe { read_payload_on(peer_id, offset, data, len) }
}

/// Copies bytes from the legacy pair's peer payload window.
///
/// # Safety
///
/// The pair handle must be open and serialized by the caller. `offset + len`
/// must stay inside the payload window, and when `len` is nonzero, `data` must
/// reference `len` writable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tgos_ivshmem_read_payload(
    offset: usize,
    data: *mut c_void,
    len: usize,
) -> c_int {
    match legacy_peer() {
        Ok(target) => unsafe { read_payload_on(target, offset, data, len) },
        Err(error) => error,
    }
}

unsafe fn write_shared_on(
    peer_id: u16,
    offset: u32,
    len: u32,
    timeout_ms: i32,
    fill: SharedWriteFn,
    context: *mut c_void,
) -> c_int {
    if len == 0 || !(0..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return -EINVAL;
    }
    let deadline = deadline_from(timeout_ms);
    let notify = session_notify(peer_id);
    let result = ensure_ready(peer_id, deadline);
    if result != 0 {
        return result;
    }

    loop {
        let step = match with_session_mut(peer_id, |session| session.shared_write_step(offset, len))
        {
            Ok(step) => step,
            Err(error) => return error,
        };
        match step {
            SharedWriteStep::Immediate(error) => return error,
            SharedWriteStep::Wait => {
                let result = wait_for_event(notify, deadline);
                if result != 0 {
                    return result;
                }
            }
            SharedWriteStep::Reserved(reservation) => {
                // SAFETY: the reservation points to the checked local shared
                // range and the backend mutex is not held here. The caller
                // contract requires fill to initialize the range and retain no
                // pointer after returning.
                unsafe {
                    fill(
                        reservation.pointer.cast(),
                        reservation.metadata.descriptor().len() as usize,
                        context,
                    );
                }
                let result = match with_session_mut(peer_id, |session| {
                    session.commit_shared_write(reservation)
                }) {
                    Ok(result) => result,
                    Err(error) => error,
                };
                return result;
            }
        }
    }
}

#[unsafe(no_mangle)]
/// Publish one shared descriptor through the selected peer session.
///
/// # Safety
///
/// `peer_id` must name a live serialized handle. `fill` must initialize its
/// complete range, must not retain the pointer, and must not reenter the same
/// handle. `context` must remain valid for the callback.
pub unsafe extern "C" fn tgos_ivshmem_write_shared_peer(
    peer_id: u16,
    offset: u32,
    len: u32,
    timeout_ms: i32,
    fill: Option<SharedWriteFn>,
    context: *mut c_void,
) -> c_int {
    let Some(fill) = fill else {
        return -EINVAL;
    };
    unsafe { write_shared_on(peer_id, offset, len, timeout_ms, fill, context) }
}

unsafe fn read_shared_on(
    peer_id: u16,
    timeout_ms: i32,
    consume: SharedReadFn,
    context: *mut c_void,
) -> c_int {
    if !(0..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return -EINVAL;
    }
    let deadline = deadline_from(timeout_ms);
    let notify = session_notify(peer_id);
    let result = ensure_ready(peer_id, deadline);
    if result != 0 {
        return result;
    }

    loop {
        let step = match with_session_mut(peer_id, Session::shared_read_step) {
            Ok(step) => step,
            Err(error) => return error,
        };
        match step {
            SharedReadStep::Immediate(error) => return error,
            SharedReadStep::Wait => {
                let result = wait_for_event(notify, deadline);
                if result != 0 {
                    return result;
                }
            }
            SharedReadStep::Reserved(reservation) => {
                // SAFETY: the reservation points to the checked, immutable peer
                // shared range and the backend mutex is not held here. The peer
                // cannot rewrite it before release, and consume must retain no
                // pointer after returning.
                unsafe {
                    consume(
                        reservation.pointer.cast(),
                        reservation.metadata.descriptor().len() as usize,
                        context,
                    );
                }
                let result = match with_session_mut(peer_id, |session| {
                    session.release_shared_read(reservation)
                }) {
                    Ok(result) => result,
                    Err(error) => error,
                };
                return result;
            }
        }
    }
}

#[unsafe(no_mangle)]
/// Consume and acknowledge one shared descriptor from the selected session.
///
/// # Safety
///
/// `peer_id` must name a live serialized handle. `consume` must not retain its
/// pointer or reenter the same handle. `context` must remain valid for the
/// callback.
pub unsafe extern "C" fn tgos_ivshmem_read_shared_peer(
    peer_id: u16,
    timeout_ms: i32,
    consume: Option<SharedReadFn>,
    context: *mut c_void,
) -> c_int {
    let Some(consume) = consume else {
        return -EINVAL;
    };
    unsafe { read_shared_on(peer_id, timeout_ms, consume, context) }
}

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    unsafe { tgos_ivshmem_backend_abort() }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static TEST_DISABLE_INTERRUPTS_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TEST_RESET_EVENT_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[unsafe(no_mangle)]
    pub extern "C" fn tgos_ivshmem_backend_disable_interrupts() {
        TEST_DISABLE_INTERRUPTS_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn tgos_ivshmem_backend_reset_event() {
        TEST_RESET_EVENT_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn tgos_ivshmem_backend_ring_peer(_target_peer: u16) -> c_int {
        0
    }

    fn session(target_peer: u16, notify: bool) -> Session {
        Session {
            target_peer,
            view: PlatformView::empty(),
            port: None,
            endpoints: None,
            previous_session: None,
            local_epoch: 0,
            peer_epoch: None,
            peer_online: false,
            lost: false,
            notify,
        }
    }

    fn reset_endpoint_cleanup_calls() {
        TEST_DISABLE_INTERRUPTS_CALLS.store(0, Ordering::SeqCst);
        TEST_RESET_EVENT_CALLS.store(0, Ordering::SeqCst);
    }

    fn endpoint_cleanup_calls() -> (usize, usize) {
        (
            TEST_DISABLE_INTERRUPTS_CALLS.load(Ordering::SeqCst),
            TEST_RESET_EVENT_CALLS.load(Ordering::SeqCst),
        )
    }

    #[test]
    fn mixed_notify_sessions_clean_up_endpoint_on_last_close() {
        for (first_notify, last_notify) in [(true, false), (false, true)] {
            reset_endpoint_cleanup_calls();
            let mut slots = [const { None }; MAX_PEERS];
            slots[1] = Some(session(1, first_notify));
            slots[2] = Some(session(2, last_notify));

            assert_eq!(close_peer_locked(&mut slots, 1), 0);
            assert_eq!(endpoint_cleanup_calls(), (0, 0));

            assert_eq!(close_peer_locked(&mut slots, 2), 0);
            assert_eq!(endpoint_cleanup_calls(), (1, 1));
        }

        reset_endpoint_cleanup_calls();
        let mut slots = [const { None }; MAX_PEERS];
        slots[1] = Some(session(1, false));
        assert_eq!(close_peer_locked(&mut slots, 1), 0);
        assert_eq!(endpoint_cleanup_calls(), (1, 1));
    }
}
