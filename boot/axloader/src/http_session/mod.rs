//! Shared `no_std` + `alloc` HTTP boot control-plane session and dispatcher.
//!
//! Both UEFI and ArceOS frontends delegate protocol gating, admission checks,
//! pre-allocation upload validation, route handling, serial binding grants,
//! status reporting, boot transaction lifecycle, response framing, and the
//! `202 Accepted` commit policy to this module. Frontends supply only socket
//! I/O, optional OTA streaming/staging, and target execution preparation.

extern crate alloc;

use alloc::{string::String, vec::Vec};

use httpboot_protocol::{DeviceOperationError, LoaderOtaState, LoaderSerialStatus, OtaSource};

use crate::{
    boot_job::{BootJob, operation_error},
    http_control::{MAX_HEADER_BYTES, parse_head},
};

mod controller;
mod dispatch;
mod preflight;
mod serial;
mod wire;

#[cfg(test)]
mod tests;

pub use controller::{BootController, ControllerConfig};
pub use serial::{
    SERIAL_BEACON_FRAME_LEN, beacon_serial_id, format_serial_beacon_frame, is_serial_bound,
};
use wire::write_error;
pub use wire::{
    BodyReadError, BodySource, RECEIVE_WINDOW, error_response_body, format_http_headers,
    format_http_response, hex_encode, read_exact_body,
};

const SEED_BOOTARG_KEY: &str = "axloader.seed=";
const SEED_BYTES: usize = 16;

/// Target execution preparation and cancellation hook supplied by each frontend.
pub trait BootBackend {
    /// Target-specific handle representing a loaded, ready-to-handoff kernel.
    type Execution;

    /// Publishes a DTB before other allocations on targets with firmware reservations.
    /// Return None without reading to use the ordinary buffered upload path.
    fn receive_dtb(
        &mut self,
        _image: &httpboot_protocol::DeviceBootImage,
        _read: &mut dyn FnMut(&mut [u8]) -> Result<(), BodyReadError>,
    ) -> Option<Result<(), DeviceOperationError>> {
        None
    }

    /// Whether the target must claim DTB reservations before receiving payloads.
    fn requires_dtb_first(&self) -> bool {
        false
    }

    /// Loads and validates `job` into a target execution handle.
    fn prepare(&mut self, job: &BootJob) -> Result<Self::Execution, DeviceOperationError>;

    /// Releases an execution handle when the `202 Accepted` response fails.
    ///
    /// Frontends with explicit firmware teardown (such as UEFI) override this
    /// method; others rely on `Drop`.
    fn cancel_execution(execution: Self::Execution) {
        drop(execution);
    }
}

/// Validated metadata for a `PUT /api/v1/ota/image` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaUploadRequest {
    /// Declared `Content-Length` in bytes.
    pub length: usize,
    /// Required SHA-256 digest decoded from `X-Image-Sha256`.
    pub expected_sha256: [u8; 32],
    /// Server-provided or device-derived update identifier UUID bytes.
    pub update_id: [u8; 36],
    /// Optional validated `X-Image-Version` header value.
    pub version: Option<String>,
    /// Resolved `X-Update-Source` header value.
    pub source: OtaSource,
}

/// Failure returned by an OTA image upload handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaUploadError {
    /// Validation, conflict, or storage error reported as a JSON HTTP error.
    Device(DeviceOperationError),
    /// Transport failure while streaming the OTA payload.
    Io(&'static str),
}

/// Optional OTA state machine hooks supplied by frontends that support A/B updates.
pub trait OtaBackend {
    /// Returns whether the running slot is an unconfirmed trial boot.
    fn trial(&self) -> bool;

    /// Returns the protocol status payload embedded in `/api/v1/status`.
    fn protocol_state(&self) -> LoaderOtaState;

    /// Returns the full JSON payload returned by `/api/v1/ota/status`.
    fn status_json(&self) -> serde_json::Value;

    /// Confirms the running trial matching `update_id` and `source`.
    fn confirm(&mut self, update_id: &str, source: OtaSource) -> Result<(), DeviceOperationError>;

    /// Derives a deterministic update UUID for a direct upload.
    fn next_direct_id(&self, digest: &[u8; 32]) -> [u8; 36];

    /// Receives and stages an OTA image payload from `initial` and `read_chunk`.
    fn upload_image(
        &mut self,
        request: &OtaUploadRequest,
        initial: &[u8],
        read_chunk: &mut dyn FnMut(&mut [u8]) -> Result<usize, BodyReadError>,
    ) -> Result<(), OtaUploadError>;
}

/// Post-response action returned to the frontend control loop.
#[derive(Debug)]
pub enum SessionAction<E> {
    /// Continue serving requests.
    None,
    /// Reboot the device after staging an OTA image.
    Reset,
    /// Close transport handles and hand off execution to the loaded kernel.
    Boot {
        /// Loaded target execution handle owned until handoff.
        execution: E,
    },
}

/// Transport edge abstraction for one accepted HTTP connection.
pub trait RequestIo {
    /// Reads up to `buf.len()` bytes from the connection.
    ///
    /// Returns `Ok(0)` on peer EOF. `serial` is passed through so polling
    /// transports (such as UEFI TCP4) can continue driving serial beacons and
    /// announcements while waiting for socket traffic.
    fn read_chunk(
        &mut self,
        buf: &mut [u8],
        serial: &mut LoaderSerialStatus,
    ) -> Result<usize, BodyReadError>;

    /// Sends one complete HTTP/1.1 JSON response and closes the connection.
    fn write_response(&mut self, status: &str, body: &[u8]) -> Result<(), &'static str>;

    /// Reports optional progress messages during uploads and handoff preparation.
    fn report_progress(&mut self, _serial: &mut LoaderSerialStatus, _message: &str) {}
}

/// Reads an HTTP request header block (bounded by [`MAX_HEADER_BYTES`]) from
/// `io` and delegates it to [`handle_request`].
pub fn read_and_handle_request<B, IO>(
    controller: &mut BootController,
    boot: &mut B,
    ota: Option<&mut dyn OtaBackend>,
    io: &mut IO,
) -> Result<SessionAction<B::Execution>, &'static str>
where
    B: BootBackend,
    IO: RequestIo,
{
    match read_request_header(controller.serial_mut(), io)? {
        HeaderOutcome::Ready(raw_request) => {
            handle_request(controller, boot, ota, &raw_request, io)
        }
        HeaderOutcome::Closed => Ok(SessionAction::None),
        HeaderOutcome::Error(error) => write_error(io, &error),
    }
}

/// Handles one HTTP request whose header block has already been read.
///
/// Protocol gating, epoch/trial admission, failed-job replay, and upload/body
/// preflight all run before any request body is allocated or read. On `202`
/// commit failure for boot start, `B::cancel_execution` is invoked explicitly
/// while preserving the ready boot job.
pub fn handle_request<B, IO>(
    controller: &mut BootController,
    boot: &mut B,
    ota: Option<&mut dyn OtaBackend>,
    raw_request: &[u8],
    io: &mut IO,
) -> Result<SessionAction<B::Execution>, &'static str>
where
    B: BootBackend,
    IO: RequestIo,
{
    let (head, header_end) = match parse_head(raw_request) {
        Ok(value) => value,
        Err(error) => return write_error(io, &operation_error("invalid_request", error)),
    };
    let initial = &raw_request[header_end..];
    let plan = match preflight::preflight(controller, ota.as_deref(), &head, initial) {
        Ok(plan) => plan,
        Err(error) => return write_error(io, &error),
    };
    dispatch::dispatch(controller, boot, ota, &head, initial, plan, io)
}

/// Parses a single `axloader.seed=<32 hex chars>` token from kernel bootargs.
///
/// Returns `None` if no token is present, if multiple tokens appear, or if the
/// value is not exactly 32 ASCII hexadecimal digits.
pub fn parse_axloader_seed(bootargs: &str) -> Option<[u8; SEED_BYTES]> {
    let mut found = None;
    for token in bootargs.split_ascii_whitespace().take_while(|t| *t != "--") {
        if token == "axloader.seed" {
            return None;
        }
        let Some(value) = token.strip_prefix(SEED_BOOTARG_KEY) else {
            continue;
        };
        if found.is_some() {
            return None;
        }
        found = Some(decode_hex_16(value)?);
    }
    found
}

enum HeaderOutcome {
    Ready(Vec<u8>),
    Closed,
    Error(DeviceOperationError),
}

fn read_request_header<IO: RequestIo>(
    serial: &mut LoaderSerialStatus,
    io: &mut IO,
) -> Result<HeaderOutcome, &'static str> {
    let mut header = alloc::vec![0_u8; MAX_HEADER_BYTES + 1];
    let mut used = 0;
    loop {
        if used >= MAX_HEADER_BYTES {
            return Ok(HeaderOutcome::Error(operation_error(
                "request_header_too_large",
                "HTTP request header exceeds the control-plane limit",
            )));
        }
        let count = match io.read_chunk(&mut header[used..], serial) {
            Ok(count) => count,
            Err(BodyReadError::Io(reason)) => return Err(reason),
            Err(BodyReadError::UnexpectedEof) => return Ok(HeaderOutcome::Closed),
            Err(BodyReadError::Overflow) => {
                return Ok(HeaderOutcome::Error(operation_error(
                    "invalid_request",
                    "header overflow",
                )));
            }
            Err(BodyReadError::OutOfMemory) => {
                return Ok(HeaderOutcome::Error(operation_error(
                    "internal_error",
                    "header allocation failed",
                )));
            }
        };
        if count == 0 {
            return Ok(HeaderOutcome::Closed);
        }
        if count > header.len() - used {
            return Ok(HeaderOutcome::Error(operation_error(
                "invalid_request",
                "header overflow",
            )));
        }
        used += count;
        if let Some(index) = header[..used]
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            if index + 4 > MAX_HEADER_BYTES {
                return Ok(HeaderOutcome::Error(operation_error(
                    "request_header_too_large",
                    "HTTP request header exceeds the control-plane limit",
                )));
            }
            header.truncate(used);
            return Ok(HeaderOutcome::Ready(header));
        }
    }
}

fn decode_hex_16(value: &str) -> Option<[u8; SEED_BYTES]> {
    if value.len() != SEED_BYTES * 2 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0_u8; SEED_BYTES];
    for (index, slot) in out.iter_mut().enumerate() {
        let start = index * 2;
        *slot = u8::from_str_radix(&value[start..start + 2], 16).ok()?;
    }
    Some(out)
}
