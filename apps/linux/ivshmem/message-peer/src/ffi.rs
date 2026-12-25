use std::{
    cmp,
    ffi::{c_int, c_void},
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr, slice,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use axivshmem::{
    IVSHMEM_SLOT_FRAGMENT_CAPACITY, IvshmemLaneError, IvshmemMessageError,
    IvshmemMessageTransferError, IvshmemPayloadDescriptor, IvshmemPayloadError,
    MessageRecordEndpoint,
};

use crate::{
    ivshmem::{
        AdapterError, ExclusiveDevice, InvalidPeer, LaneBusy, LaneLease, PeerSelectionRequired,
        UnsupportedProfile, WriterLockBusy,
    },
    record::{LinuxMessageEndpoint, PendingEndpoint, PendingReady, SessionLost},
};

const MAX_RECORD_BYTES: usize = 48;
const MAX_TIMEOUT_MS: i32 = 60_000;
const EVENT_WAIT: Duration = Duration::from_millis(25);
const _: () = assert!(MAX_RECORD_BYTES <= IVSHMEM_SLOT_FRAGMENT_CAPACITY);

/// One process-local Linux ivshmem Message V1 connection.
///
/// The C header exposes this type as `struct ivshmem`. A handle owns one peer lane
/// and shares the process-wide mapping owner with other lane handles.
pub struct LinuxIvshmem {
    session: Option<Session>,
    lost: bool,
    /// Connection-wide notification switch, shared with the live session.
    notify: Arc<AtomicBool>,
    _lane: Option<LaneLease>,
}

enum Session {
    Pending(OwnedPending),
    Connected(OwnedConnected),
}

struct OwnedPending {
    pending: PendingEndpoint<'static>,
    _device: StableDevice,
}

struct OwnedConnected {
    endpoint: LinuxMessageEndpoint<'static>,
    _device: StableDevice,
}

enum OwnedReady {
    Waiting(OwnedPending),
    Connected(OwnedConnected),
}

/// Keeps an `ExclusiveDevice` allocation alive while endpoints with a
/// `'static` phantom borrow use its non-moving BAR mappings.
struct StableDevice(Arc<ExclusiveDevice>);

impl StableDevice {
    fn take_endpoint(
        &self,
        peer: u16,
        notify: Arc<AtomicBool>,
    ) -> Result<PendingEndpoint<'static>> {
        let device = Arc::as_ptr(&self.0);
        // SAFETY: StableDevice owns an Arc clone and is stored beside the
        // returned endpoint, so the allocation cannot drop first. Arc keeps the
        // ExclusiveDevice address stable for the endpoint's phantom lifetime.
        let device: &'static ExclusiveDevice = unsafe { &*device };
        device.take_peer_endpoint(u32::from(peer), notify)
    }
}

impl OwnedPending {
    fn open(device: StableDevice, peer: u16, notify: Arc<AtomicBool>) -> Result<Self> {
        let pending = device.take_endpoint(peer, notify)?;
        Ok(Self {
            pending,
            _device: device,
        })
    }

    fn poll_ready(self) -> Result<OwnedReady> {
        let Self {
            pending,
            _device: device,
        } = self;
        match pending.poll_ready()? {
            PendingReady::Waiting(pending) => Ok(OwnedReady::Waiting(Self {
                pending,
                _device: device,
            })),
            PendingReady::Connected(endpoint) => Ok(OwnedReady::Connected(OwnedConnected {
                endpoint,
                _device: device,
            })),
        }
    }
}

static SHARED_DEVICE: OnceLock<Mutex<Weak<ExclusiveDevice>>> = OnceLock::new();

fn shared_device() -> Result<Arc<ExclusiveDevice>> {
    let registry = SHARED_DEVICE.get_or_init(|| Mutex::new(Weak::new()));
    let mut current = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(device) = current.upgrade() {
        return Ok(device);
    }
    let device = Arc::new(ExclusiveDevice::open()?);
    *current = Arc::downgrade(&device);
    Ok(device)
}

impl LinuxIvshmem {
    fn open() -> Result<Self> {
        let device = shared_device()?;
        let peer = device
            .legacy_remote_peer()
            .ok_or_else(|| anyhow::Error::new(PeerSelectionRequired))?;
        Self::from_device(device, peer)
    }

    fn open_peer(peer: u16) -> Result<Self> {
        let device = shared_device()?;
        if !device.supports_message_lanes() {
            return Err(anyhow::Error::new(UnsupportedProfile)
                .context("ivshmem_open_peer requires the message-lane profile"));
        }
        Self::from_device(device, peer)
    }

    fn from_device(device: Arc<ExclusiveDevice>, peer: u16) -> Result<Self> {
        let lane = device.claim_lane(u32::from(peer))?;
        let stable = StableDevice(Arc::clone(&device));
        // Every connection starts with the doorbell notification path enabled.
        let notify = Arc::new(AtomicBool::new(true));
        let pending = OwnedPending::open(stable, peer, Arc::clone(&notify))?;
        Ok(Self {
            session: Some(Session::Pending(pending)),
            lost: false,
            notify,
            _lane: Some(lane),
        })
    }

    fn ensure_ready(&mut self, deadline: OperationDeadline) -> c_int {
        if self.lost {
            return -libc::EPIPE;
        }
        loop {
            let Some(session) = self.session.take() else {
                return -libc::ENODEV;
            };
            match session {
                Session::Pending(pending) => match pending.poll_ready() {
                    Ok(OwnedReady::Connected(endpoint)) => {
                        self.session = Some(Session::Connected(endpoint));
                        return 0;
                    }
                    Ok(OwnedReady::Waiting(mut pending)) => {
                        let remaining = deadline.remaining();
                        if remaining.is_zero() {
                            self.session = Some(Session::Pending(pending));
                            return -libc::EAGAIN;
                        }
                        let waited = pending
                            .pending
                            .wait_for_progress(cmp::min(remaining, EVENT_WAIT));
                        if let Err(error) = waited {
                            return self.fail(&error);
                        }
                        self.session = Some(Session::Pending(pending));
                    }
                    Err(error) => return self.fail(&error),
                },
                Session::Connected(mut endpoint) => {
                    let result = endpoint.endpoint.session_is_current();
                    match result {
                        Ok(true) => {
                            self.session = Some(Session::Connected(endpoint));
                            return 0;
                        }
                        Ok(false) => return self.lose(),
                        Err(error) => return self.fail(&error),
                    }
                }
            }
        }
    }

    fn send(&mut self, input: &[u8], deadline: OperationDeadline) -> c_int {
        let ready = self.ensure_ready(deadline);
        if ready != 0 {
            return ready;
        }
        let outcome = match self.session.as_mut() {
            Some(Session::Connected(connected)) => {
                send_record(&mut connected.endpoint, input, deadline)
            }
            _ => return -libc::ENODEV,
        };
        match outcome {
            SendOutcome::Complete => 0,
            SendOutcome::Error(error) => error,
            SendOutcome::Fatal(error) => self.fail(&error),
        }
    }

    fn recv(&mut self, output: &mut [u8], deadline: OperationDeadline) -> c_int {
        let ready = self.ensure_ready(deadline);
        if ready != 0 {
            return ready;
        }
        let outcome = match self.session.as_mut() {
            Some(Session::Connected(connected)) => {
                receive_record(&mut connected.endpoint, output, deadline)
            }
            _ => return -libc::ENODEV,
        };
        match outcome {
            ReceiveOutcome::Length(length) => length,
            ReceiveOutcome::Error(error) => error,
            ReceiveOutcome::Fatal(error) => self.fail(&error),
        }
    }

    fn write_shared(
        &mut self,
        offset: u32,
        len: u32,
        deadline: OperationDeadline,
        fill: unsafe extern "C" fn(*mut c_void, usize, *mut c_void),
        context: *mut c_void,
    ) -> c_int {
        let ready = self.ensure_ready(deadline);
        if ready != 0 {
            return ready;
        }
        let outcome = match self.session.as_mut() {
            Some(Session::Connected(connected)) => {
                write_shared_record(
                    &mut connected.endpoint,
                    offset,
                    len,
                    deadline,
                    |bytes, bytes_len| {
                        // SAFETY: the exported C entry point requires the
                        // callback to initialize the complete bounded range.
                        unsafe { fill(bytes.cast(), bytes_len, context) }
                    },
                )
            }
            _ => return -libc::ENODEV,
        };
        match outcome {
            SharedOutcome::Complete => 0,
            SharedOutcome::Again => -libc::EAGAIN,
            SharedOutcome::Invalid => -libc::EINVAL,
            SharedOutcome::Unsupported => -libc::EOPNOTSUPP,
            SharedOutcome::Fatal(error) => self.fail(&error),
        }
    }

    fn read_shared(
        &mut self,
        deadline: OperationDeadline,
        consume: unsafe extern "C" fn(*const c_void, usize, *mut c_void),
        context: *mut c_void,
    ) -> c_int {
        let ready = self.ensure_ready(deadline);
        if ready != 0 {
            return ready;
        }
        let outcome = match self.session.as_mut() {
            Some(Session::Connected(connected)) => {
                read_shared_record(&mut connected.endpoint, deadline, |bytes, bytes_len| {
                    // SAFETY: the exported C entry point requires the callback
                    // to consume these bytes without retaining them.
                    unsafe { consume(bytes.cast(), bytes_len, context) }
                })
            }
            _ => return -libc::ENODEV,
        };
        match outcome {
            SharedOutcome::Complete => 0,
            SharedOutcome::Again => -libc::EAGAIN,
            SharedOutcome::Invalid => -libc::EINVAL,
            SharedOutcome::Unsupported => -libc::EOPNOTSUPP,
            SharedOutcome::Fatal(error) => self.fail(&error),
        }
    }

    fn lose(&mut self) -> c_int {
        self.session = None;
        self.lost = true;
        -libc::EPIPE
    }

    fn fail(&mut self, error: &anyhow::Error) -> c_int {
        let error_no = operation_errno(error);
        self.session = None;
        self.lost = true;
        error_no
    }
}

enum SendOutcome {
    Complete,
    Error(c_int),
    Fatal(anyhow::Error),
}

enum ReceiveOutcome {
    Length(c_int),
    Error(c_int),
    Fatal(anyhow::Error),
}

enum SharedOutcome {
    Complete,
    Again,
    Invalid,
    Unsupported,
    Fatal(anyhow::Error),
}

fn send_record(
    endpoint: &mut LinuxMessageEndpoint<'_>,
    input: &[u8],
    deadline: OperationDeadline,
) -> SendOutcome {
    if let Err(error) = endpoint
        .start_record(input.len() as u64)
        .context("failed to start a Linux IVSHMEM message")
    {
        return SendOutcome::Fatal(error);
    }
    let mut consumed = 0;
    loop {
        let progress = match endpoint.write_record(&input[consumed..]) {
            Ok(progress) => progress,
            Err(error) => return SendOutcome::Fatal(error),
        };
        consumed = match consumed.checked_add(progress.transferred()) {
            Some(consumed) if consumed <= input.len() => consumed,
            _ => {
                return SendOutcome::Fatal(anyhow!(
                    "Linux IVSHMEM sender reported invalid progress: consumed={consumed} \
                     transferred={} total={}",
                    progress.transferred(),
                    input.len()
                ));
            }
        };
        if progress.is_complete() {
            return if consumed == input.len() {
                SendOutcome::Complete
            } else {
                SendOutcome::Fatal(anyhow!(
                    "Linux IVSHMEM sender completed {consumed} of {} bytes",
                    input.len()
                ))
            };
        }

        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return match endpoint
                .abort_record()
                .context("failed to abort a timed-out Linux IVSHMEM message")
            {
                Ok(()) => SendOutcome::Error(-libc::EAGAIN),
                Err(error) => SendOutcome::Fatal(error),
            };
        }
        if let Err(error) = endpoint.wait_for_progress_timeout(cmp::min(remaining, EVENT_WAIT)) {
            return SendOutcome::Fatal(error);
        }
    }
}

fn receive_record(
    endpoint: &mut LinuxMessageEndpoint<'_>,
    output: &mut [u8],
    deadline: OperationDeadline,
) -> ReceiveOutcome {
    loop {
        let record_len = match endpoint.peek_record_len() {
            Ok(Some(record_len)) => Some(record_len),
            Ok(None) => None,
            Err(error) => return ReceiveOutcome::Fatal(error),
        };
        if let Some(record_len) = record_len {
            let record_len = match usize::try_from(record_len) {
                Ok(record_len) if (1..=MAX_RECORD_BYTES).contains(&record_len) => record_len,
                // Keep the record at the ring head so the caller can diagnose
                // or close the session without silently consuming it.
                _ => return ReceiveOutcome::Error(-libc::EMSGSIZE),
            };
            if record_len > output.len() {
                return ReceiveOutcome::Error(-libc::ENOSPC);
            }
            match endpoint.complete_record_available() {
                Ok(true) => {}
                Ok(false) => {
                    let remaining = deadline.remaining();
                    if remaining.is_zero() {
                        return ReceiveOutcome::Error(-libc::EAGAIN);
                    }
                    if let Err(error) =
                        endpoint.wait_for_progress_timeout(cmp::min(remaining, EVENT_WAIT))
                    {
                        return ReceiveOutcome::Fatal(error);
                    }
                    continue;
                }
                Err(error) => return ReceiveOutcome::Fatal(error),
            }
            let progress = match endpoint.read_record(&mut output[..record_len]) {
                Ok(progress) => progress,
                Err(error) => return ReceiveOutcome::Fatal(error),
            };
            return if progress.is_complete() && progress.transferred() == record_len {
                ReceiveOutcome::Length(record_len as c_int)
            } else {
                ReceiveOutcome::Fatal(anyhow!(
                    "Linux IVSHMEM receiver completed={} transferred={} expected={record_len}",
                    progress.is_complete(),
                    progress.transferred()
                ))
            };
        }

        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return ReceiveOutcome::Error(-libc::EAGAIN);
        }
        if let Err(error) = endpoint.wait_for_progress_timeout(cmp::min(remaining, EVENT_WAIT)) {
            return ReceiveOutcome::Fatal(error);
        }
    }
}

fn write_shared_record(
    endpoint: &mut LinuxMessageEndpoint<'_>,
    offset: u32,
    len: u32,
    deadline: OperationDeadline,
    fill: impl FnOnce(*mut u8, usize),
) -> SharedOutcome {
    let Some(available) = endpoint.shared_payload_available_len() else {
        return SharedOutcome::Unsupported;
    };
    if !shared_range_valid(offset, len, available) {
        return SharedOutcome::Invalid;
    }

    loop {
        match endpoint.shared_send_credit() {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => return SharedOutcome::Fatal(error),
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return SharedOutcome::Again;
        }
        if let Err(error) = endpoint.wait_for_progress_timeout(cmp::min(remaining, EVENT_WAIT)) {
            return SharedOutcome::Fatal(error);
        }
    }

    // SAFETY: the exported C caller owns the callback contract for the filled
    // range; the C ABI wrapper has already checked that the callback is nonnull.
    match unsafe { endpoint.publish_shared_payload(offset, len, fill) } {
        Ok(()) => SharedOutcome::Complete,
        Err(error) => SharedOutcome::Fatal(error),
    }
}

fn read_shared_record(
    endpoint: &mut LinuxMessageEndpoint<'_>,
    deadline: OperationDeadline,
    consume: impl FnOnce(*const u8, usize),
) -> SharedOutcome {
    if endpoint.shared_payload_available_len().is_none() {
        return SharedOutcome::Unsupported;
    }

    let view = loop {
        match endpoint.poll_shared_payload() {
            Ok(Some(view)) => break view,
            Ok(None) => {}
            Err(error) => return SharedOutcome::Fatal(error),
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return SharedOutcome::Again;
        }
        if let Err(error) = endpoint.wait_for_progress_timeout(cmp::min(remaining, EVENT_WAIT)) {
            return SharedOutcome::Fatal(error);
        }
    };

    // SAFETY: the exported C caller owns the callback contract and the checked
    // view remains live until acknowledgement below.
    match unsafe { endpoint.consume_shared_payload(view, consume) } {
        Ok(()) => SharedOutcome::Complete,
        Err(error) => SharedOutcome::Fatal(error),
    }
}

fn shared_range_valid(offset: u32, len: u32, available: usize) -> bool {
    let Ok(descriptor) = IvshmemPayloadDescriptor::new(offset, len) else {
        return false;
    };
    descriptor.validate_in_window(available).is_ok()
}

#[derive(Clone, Copy, Debug)]
struct OperationDeadline {
    end: Instant,
}

impl OperationDeadline {
    fn new(timeout_ms: i32) -> Result<Self, c_int> {
        if !(0..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(-libc::EINVAL);
        }
        Ok(Self {
            end: Instant::now() + Duration::from_millis(timeout_ms as u64),
        })
    }

    fn remaining(self) -> Duration {
        self.end.saturating_duration_since(Instant::now())
    }
}

fn record_input_len(bytes: *const c_void, len: usize) -> Result<usize, c_int> {
    if len == 0 {
        return Err(-libc::EINVAL);
    }
    if len > MAX_RECORD_BYTES {
        return Err(-libc::EMSGSIZE);
    }
    if bytes.is_null() {
        return Err(-libc::EINVAL);
    }
    Ok(len)
}

fn receive_buffer_len(buffer: *mut c_void, cap: usize) -> Result<usize, c_int> {
    if cap == 0 || buffer.is_null() {
        return Err(-libc::EINVAL);
    }
    Ok(cap.min(MAX_RECORD_BYTES))
}

/// Opens the provisioned native two-peer ivshmem-pci endpoint.
///
/// A message-lane profile requires [`ivshmem_open_peer`] and returns
/// `-EDESTADDRREQ` here.
///
/// # Safety
///
/// `out` must point to writable storage for one handle pointer. The caller
/// must eventually pass a successful handle to exactly one `ivshmem_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_open(out: *mut *mut LinuxIvshmem) -> c_int {
    if out.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: the caller supplied one writable pointer slot.
    unsafe { out.write(ptr::null_mut()) };

    match catch_unwind(AssertUnwindSafe(LinuxIvshmem::open)) {
        Ok(Ok(handle)) => {
            // SAFETY: the caller supplied one writable pointer slot.
            unsafe { out.write(Box::into_raw(Box::new(handle))) };
            0
        }
        Ok(Err(error)) => open_errno(&error),
        Err(_) => -libc::EIO,
    }
}

/// Opens one peer lane selected by its logical ivshmem slot.
///
/// # Safety
///
/// `out` must point to writable storage for one handle pointer. The caller
/// must eventually pass a successful handle to exactly one `ivshmem_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_open_peer(peer_id: u16, out: *mut *mut LinuxIvshmem) -> c_int {
    if out.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: the caller supplied one writable pointer slot.
    unsafe { out.write(ptr::null_mut()) };

    match catch_unwind(AssertUnwindSafe(|| LinuxIvshmem::open_peer(peer_id))) {
        Ok(Ok(handle)) => {
            // SAFETY: the caller supplied one writable pointer slot.
            unsafe { out.write(Box::into_raw(Box::new(handle))) };
            0
        }
        Ok(Err(error)) => open_errno(&error),
        Err(_) => -libc::EIO,
    }
}

/// Lists logical remote ivshmem slots in ascending slot order.
///
/// The list excludes this guest and includes offline peers. With `peers=NULL`
/// and `cap=0`, the call returns the count without writing an array. A smaller
/// non-NULL buffer returns `-ENOSPC` without partial output.
///
/// # Safety
///
/// When `peers` is non-NULL, it must address `cap` writable `uint16_t` slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_list_peers(peers: *mut u16, cap: usize) -> c_int {
    if peers.is_null() && cap != 0 {
        return -libc::EINVAL;
    }

    let result = match catch_unwind(AssertUnwindSafe(|| {
        let device = shared_device()?;
        device.message_peer_slots()
    })) {
        Ok(Ok(slots)) => slots,
        Ok(Err(error)) => return open_errno(&error),
        Err(_) => return -libc::EIO,
    };
    let count = match c_int::try_from(result.len()) {
        Ok(count) => count,
        Err(_) => return -libc::EOVERFLOW,
    };
    if peers.is_null() {
        return count;
    }
    if cap < result.len() {
        return -libc::ENOSPC;
    }
    if !result.is_empty() {
        // SAFETY: the NULL count-query path returned above, and the caller
        // provides cap writable elements with the preceding fit check.
        unsafe { ptr::copy_nonoverlapping(result.as_ptr(), peers, result.len()) };
    }
    count
}

/// Sends one complete Message V1 record.
///
/// # Safety
///
/// `handle` must be a live handle from `ivshmem_open` or `ivshmem_open_peer`. `bytes` must reference
/// `len` readable bytes that remain valid and immutable for the duration of
/// this potentially blocking call. Calls on one handle must be serialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_send(
    handle: *mut LinuxIvshmem,
    bytes: *const c_void,
    len: usize,
    timeout_ms: c_int,
) -> c_int {
    let deadline = match OperationDeadline::new(timeout_ms) {
        Ok(deadline) => deadline,
        Err(error) => return error,
    };
    let input_len = match record_input_len(bytes, len) {
        Ok(input_len) => input_len,
        Err(error) => return error,
    };
    if handle.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: the caller supplies `input_len` readable bytes and keeps them
    // immutable until this call returns. `record_input_len` bounds it to 48.
    let input = unsafe { slice::from_raw_parts(bytes.cast::<u8>(), input_len) };

    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller guarantees a live, exclusively used handle for
        // this serialized call.
        unsafe { (&mut *handle).send(input, deadline) }
    })) {
        Ok(result) => result,
        Err(_) => {
            // SAFETY: the caller supplied a live handle. Its partially updated
            // session cannot be reused after an internal panic, so poison it
            // before returning the one-time internal error.
            unsafe { (&mut *handle).lose() };
            -libc::EIO
        }
    }
}

/// Receives one complete Message V1 record.
///
/// # Safety
///
/// `handle` must be a live handle from `ivshmem_open` or `ivshmem_open_peer`. `buffer` must reference
/// `min(cap, 48)` writable bytes that remain valid until this potentially
/// blocking call returns. Calls on one handle must be serialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_recv(
    handle: *mut LinuxIvshmem,
    buffer: *mut c_void,
    cap: usize,
    timeout_ms: c_int,
) -> c_int {
    let deadline = match OperationDeadline::new(timeout_ms) {
        Ok(deadline) => deadline,
        Err(error) => return error,
    };
    let output_len = match receive_buffer_len(buffer, cap) {
        Ok(output_len) => output_len,
        Err(error) => return error,
    };
    if handle.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: the caller keeps at least `min(cap, 48)` writable bytes valid and
    // exclusively borrowed until this call returns.
    let output = unsafe { slice::from_raw_parts_mut(buffer.cast::<u8>(), output_len) };

    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller guarantees a live, exclusively used handle for
        // this serialized call.
        unsafe { (&mut *handle).recv(output, deadline) }
    })) {
        Ok(result) => result,
        Err(_) => {
            // SAFETY: the caller supplied a live handle. Its partially updated
            // session cannot be reused after an internal panic, so poison it
            // before returning the one-time internal error.
            unsafe { (&mut *handle).lose() };
            -libc::EIO
        }
    }
}

/// Fills and publishes one descriptor-backed payload through the selected lane.
///
/// The callback receives exactly the requested shared-memory range and must
/// initialize every byte. It runs without a global lock and must not retain the
/// bytes or reenter the same connection.
/// The timeout covers handshake and outgoing-credit polling, not callback work.
/// Returns 0 after the descriptor is published; peer acknowledgement is the
/// credit required by the next write.
///
/// # Safety
///
/// `connection` must be a live, exclusively used handle. `fill` must be a valid
/// callback for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_write_shared(
    connection: *mut LinuxIvshmem,
    offset: u32,
    len: u32,
    timeout_ms: c_int,
    fill: Option<unsafe extern "C" fn(*mut c_void, usize, *mut c_void)>,
    context: *mut c_void,
) -> c_int {
    let deadline = match OperationDeadline::new(timeout_ms) {
        Ok(deadline) => deadline,
        Err(error) => return error,
    };
    if connection.is_null() {
        return -libc::EINVAL;
    }
    let Some(fill) = fill else {
        return -libc::EINVAL;
    };

    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller guarantees a live, exclusively used handle.
        unsafe { (&mut *connection).write_shared(offset, len, deadline, fill, context) }
    })) {
        Ok(result) => result,
        Err(_) => {
            // SAFETY: the caller supplied a live handle; poison it after an
            // internal panic so the partially updated session cannot be reused.
            unsafe { (&mut *connection).lose() };
            -libc::EIO
        }
    }
}

/// Consumes and acknowledges one descriptor-backed payload.
///
/// The callback receives the bounded peer payload window and must not retain
/// the bytes or reenter the same connection. The descriptor is acknowledged only
/// after the callback returns. The timeout covers handshake and descriptor
/// polling, not callback work.
///
/// # Safety
///
/// `connection` must be a live, exclusively used handle. `consume` must be a
/// valid callback for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_read_shared(
    connection: *mut LinuxIvshmem,
    timeout_ms: c_int,
    consume: Option<unsafe extern "C" fn(*const c_void, usize, *mut c_void)>,
    context: *mut c_void,
) -> c_int {
    let deadline = match OperationDeadline::new(timeout_ms) {
        Ok(deadline) => deadline,
        Err(error) => return error,
    };
    if connection.is_null() {
        return -libc::EINVAL;
    }
    let Some(consume) = consume else {
        return -libc::EINVAL;
    };

    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller guarantees a live, exclusively used handle.
        unsafe { (&mut *connection).read_shared(deadline, consume, context) }
    })) {
        Ok(result) => result,
        Err(_) => {
            // SAFETY: the caller supplied a live handle; poison it after an
            // internal panic so the partially updated session cannot be reused.
            unsafe { (&mut *connection).lose() };
            -libc::EIO
        }
    }
}

/// Selects whether this connection notifies its peer through the doorbell.
///
/// Zero silences the peer doorbell and every other BAR0 access this connection
/// would perform while transferring records; the shared-memory rings carry the
/// records unchanged, and the application polls them with `timeout_ms = 0`.
///
/// # Safety
///
/// `connection` must be a live, exclusively used handle whose calls are
/// serialized by the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_set_notify(
    connection: *mut LinuxIvshmem,
    enabled: c_int,
) -> c_int {
    if connection.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: the caller guarantees a live handle and serialized access, so the
    // shared switch is not written while another operation reads it.
    unsafe { (&*connection).notify.store(enabled != 0, Ordering::Relaxed) };
    0
}

/// Drops one endpoint before its device mappings and invalidates its session.
///
/// # Safety
///
/// `handle` must be a live handle from `ivshmem_open` or `ivshmem_open_peer`, and no other call may
/// be using it. The handle is invalid when this function returns, including
/// after an error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ivshmem_close(handle: *mut LinuxIvshmem) -> c_int {
    if handle.is_null() {
        return -libc::EINVAL;
    }

    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller transfers the single raw ownership created by
        // ivshmem_open and guarantees no concurrent use.
        drop(unsafe { Box::from_raw(handle) });
    })) {
        Ok(()) => 0,
        Err(_) => -libc::EIO,
    }
}

fn open_errno(error: &anyhow::Error) -> c_int {
    if error.chain().any(|cause| cause.is::<WriterLockBusy>()) {
        return -libc::EBUSY;
    }
    if error
        .chain()
        .any(|cause| cause.is::<PeerSelectionRequired>())
    {
        return -libc::EDESTADDRREQ;
    }
    if error.chain().any(|cause| cause.is::<InvalidPeer>()) {
        return -libc::EINVAL;
    }
    if error.chain().any(|cause| cause.is::<LaneBusy>()) {
        return -libc::EBUSY;
    }
    if error
        .chain()
        .any(|cause| cause.is::<UnsupportedProfile>() || cause.is::<IvshmemLaneError>())
    {
        return -libc::EOPNOTSUPP;
    }
    if let Some(error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
    {
        return match error.raw_os_error() {
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => -libc::EBUSY,
            Some(code) if code > 0 => -code,
            _ => -libc::EIO,
        };
    }
    if let Some(error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<AdapterError>())
    {
        return match error.code() {
            -1 | -2 | -6 => -libc::ENODEV,
            -3 => -libc::EOPNOTSUPP,
            -7 => -libc::ETIMEDOUT,
            -8 => -libc::ENOMEM,
            -9 => -libc::EINVAL,
            _ => -libc::EIO,
        };
    }
    -libc::EIO
}

fn operation_errno(error: &anyhow::Error) -> c_int {
    let unsupported = error.chain().any(|cause| {
        cause.is::<UnsupportedProfile>()
            || cause
                .downcast_ref::<IvshmemPayloadError>()
                .is_some_and(|error| {
                    matches!(
                        error,
                        IvshmemPayloadError::FeatureNotNegotiated
                            | IvshmemPayloadError::WindowTooSmall { .. }
                    )
                })
    });
    if unsupported {
        return -libc::EOPNOTSUPP;
    }

    let session_lost = error.chain().any(|cause| {
        cause.downcast_ref::<SessionLost>().is_some()
            || cause
                .downcast_ref::<IvshmemMessageTransferError>()
                .is_some_and(|error| *error == IvshmemMessageTransferError::SessionLost)
            || cause
                .downcast_ref::<IvshmemPayloadError>()
                .is_some_and(|error| {
                    matches!(
                        error,
                        IvshmemPayloadError::SessionChanged
                            | IvshmemPayloadError::NotReady { .. }
                            | IvshmemPayloadError::StaleToken
                            | IvshmemPayloadError::InvalidSequence { .. }
                            | IvshmemPayloadError::SequenceExhausted { .. }
                            | IvshmemPayloadError::Message(
                                IvshmemMessageError::SessionNotReady { .. }
                            )
                    )
                })
    });
    if session_lost {
        -libc::EPIPE
    } else {
        -libc::EIO
    }
}

#[cfg(test)]
mod tests {
    use std::ptr::NonNull;

    use super::*;

    #[test]
    fn message_length_policy_accepts_only_nonempty_records_within_limit() {
        let bytes = NonNull::<u8>::dangling().as_ptr().cast();

        assert_eq!(record_input_len(bytes, 0), Err(-libc::EINVAL));
        assert_eq!(record_input_len(bytes, 1), Ok(1));
        assert_eq!(
            record_input_len(bytes, MAX_RECORD_BYTES),
            Ok(MAX_RECORD_BYTES)
        );
        assert_eq!(
            record_input_len(bytes, MAX_RECORD_BYTES + 1),
            Err(-libc::EMSGSIZE)
        );
        assert_eq!(record_input_len(ptr::null(), 1), Err(-libc::EINVAL));
    }

    #[test]
    fn receive_capacity_is_nonzero_and_capped_before_slice_creation() {
        let buffer = NonNull::<u8>::dangling().as_ptr().cast();

        assert_eq!(receive_buffer_len(buffer, 0), Err(-libc::EINVAL));
        assert_eq!(receive_buffer_len(ptr::null_mut(), 1), Err(-libc::EINVAL));
        assert_eq!(receive_buffer_len(buffer, 1), Ok(1));
        assert_eq!(
            receive_buffer_len(buffer, MAX_RECORD_BYTES + 1),
            Ok(MAX_RECORD_BYTES)
        );
        assert_eq!(receive_buffer_len(buffer, usize::MAX), Ok(MAX_RECORD_BYTES));
    }

    #[test]
    fn timeout_policy_accepts_zero_through_sixty_seconds() {
        assert_eq!(OperationDeadline::new(-1).unwrap_err(), -libc::EINVAL);
        assert!(OperationDeadline::new(0).is_ok());
        assert!(OperationDeadline::new(MAX_TIMEOUT_MS).is_ok());
        assert_eq!(
            OperationDeadline::new(MAX_TIMEOUT_MS + 1).unwrap_err(),
            -libc::EINVAL
        );
    }

    #[test]
    fn lost_handle_returns_epipe_for_every_operation() {
        let deadline = OperationDeadline::new(0).unwrap();
        let mut handle = LinuxIvshmem {
            session: None,
            lost: true,
            notify: Arc::new(AtomicBool::new(true)),
            _lane: None,
        };
        let mut output = [0; 1];

        assert_eq!(handle.ensure_ready(deadline), -libc::EPIPE);
        assert_eq!(handle.send(b"x", deadline), -libc::EPIPE);
        assert_eq!(handle.recv(&mut output, deadline), -libc::EPIPE);
        assert_eq!(handle.send(b"x", deadline), -libc::EPIPE);
    }

    #[test]
    fn notify_switch_rejects_a_null_handle_and_updates_the_connection() {
        // SAFETY: a NULL handle returns before any pointer is dereferenced.
        assert_eq!(
            unsafe { ivshmem_set_notify(ptr::null_mut(), 0) },
            -libc::EINVAL
        );

        let mut handle = LinuxIvshmem {
            session: None,
            lost: true,
            notify: Arc::new(AtomicBool::new(true)),
            _lane: None,
        };
        let shared = Arc::clone(&handle.notify);

        // SAFETY: `handle` is live and used by this thread alone, exactly as the
        // exported entry point requires.
        unsafe {
            assert_eq!(ivshmem_set_notify(&mut handle, 0), 0);
            assert!(!shared.load(Ordering::Relaxed));
            assert_eq!(ivshmem_set_notify(&mut handle, 7), 0);
            assert!(shared.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn peer_list_api_validates_output_slots_before_device_access() {
        // SAFETY: both invalid calls return before dereferencing any pointer.
        unsafe {
            assert_eq!(ivshmem_open_peer(0, ptr::null_mut()), -libc::EINVAL);
            assert_eq!(ivshmem_list_peers(ptr::null_mut(), 1), -libc::EINVAL);
        }
    }

    #[test]
    fn lane_open_errors_map_to_distinct_errno_values() {
        assert_eq!(
            open_errno(&anyhow::Error::new(PeerSelectionRequired)),
            -libc::EDESTADDRREQ
        );
        assert_eq!(open_errno(&anyhow::Error::new(InvalidPeer)), -libc::EINVAL);
        assert_eq!(
            open_errno(&anyhow::Error::new(LaneBusy { peer: 1 })),
            -libc::EBUSY
        );
        assert_eq!(
            open_errno(&anyhow::Error::new(UnsupportedProfile)),
            -libc::EOPNOTSUPP
        );
    }

    #[test]
    fn shared_payload_range_and_feature_errors_are_distinct() {
        assert!(shared_range_valid(0, 1, 1));
        assert!(!shared_range_valid(0, 0, 1));
        assert!(!shared_range_valid(1, 2, 2));

        assert_eq!(
            operation_errno(&anyhow::Error::new(
                IvshmemPayloadError::FeatureNotNegotiated
            )),
            -libc::EOPNOTSUPP
        );
        assert_eq!(
            operation_errno(&anyhow::Error::new(IvshmemPayloadError::SessionChanged)),
            -libc::EPIPE
        );
    }

    #[test]
    fn only_confirmed_session_loss_maps_to_epipe() {
        assert_eq!(
            operation_errno(&crate::record::session_lost("session reset")),
            -libc::EPIPE
        );
        assert_eq!(
            operation_errno(&anyhow::Error::msg("device failure")),
            -libc::EIO
        );
    }
}
