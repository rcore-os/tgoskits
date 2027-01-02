//! Platform-independent HTTP control-plane framing and validation.

extern crate alloc;

use alloc::{string::String, vec::Vec};
#[cfg(feature = "qemu-fail-202-write")]
use core::sync::atomic::{AtomicBool, Ordering};

use httpboot_protocol::{
    DEVICE_PROTOCOL_VERSION_HEADER, DeviceOperationError, MAX_HTTP_BOOT_DTB_BYTES, OtaSource,
};
use thiserror::Error;

use crate::{
    boot_job::{FileKind, operation_error},
    integrity::decode_sha256,
};

/// Maximum HTTP header block size in bytes, including the terminating blank line.
pub const MAX_HEADER_BYTES: usize = 4 * 1024;
/// JSON escaping can double the command line. Reserve another KiB for descriptors and framing.
pub const MAX_BOOT_MANIFEST_BYTES: usize = 2 * httpboot_protocol::MAX_HOST_CMDLINE_BYTES + 1024;
/// Maximum body size for serial-continuation and OTA-confirmation requests, in bytes.
pub const MAX_SERIAL_BINDING_BYTES: usize = 1024;
/// Maximum image payload size in bytes accepted by control routes, loader allocations,
/// and EFI validation.
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum kernel payload size in bytes accepted by AArch64 direct HTTP boot and pull mode.
pub const MAX_ARM64_KERNEL_BYTES: usize = 128 * 1024 * 1024;
#[cfg(feature = "qemu-fail-202-write")]
pub(crate) const QEMU_202_WRITE_FAILURE_BOOT_ID: &str = "qemu-202-write-failure";

#[cfg(feature = "qemu-fail-202-write")]
static QEMU_202_WRITE_FAILURE_PENDING: AtomicBool = AtomicBool::new(true);

/// Select the first test-only request that must fail its 202 commit.
///
/// This trigger is compiled out of production builds.
#[doc(hidden)]
pub fn qemu_202_write_failure(boot_id: &str) -> bool {
    #[cfg(feature = "qemu-fail-202-write")]
    {
        boot_id == QEMU_202_WRITE_FAILURE_BOOT_ID
            && QEMU_202_WRITE_FAILURE_PENDING.swap(false, Ordering::SeqCst)
    }
    #[cfg(not(feature = "qemu-fail-202-write"))]
    {
        let _ = boot_id;
        false
    }
}

/// The parsed request line and headers. The body is read by the transport
/// adapter after this bounded framing step completes.
#[derive(Debug, PartialEq, Eq)]
pub struct RequestHead {
    /// HTTP request method parsed from the request line.
    pub method: String,
    /// Request target path parsed from the request line.
    pub path: String,
    /// Header name/value pairs in wire order; repeatable headers are preserved.
    pub headers: Vec<(String, String)>,
    /// Declared `Content-Length` in bytes, or zero when the header is absent.
    pub content_length: usize,
}

/// The control-plane operation selected by a request method and path.
///
/// Dynamic path components borrow from the request path so classification
/// does not allocate or move ownership into the transport adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// `GET /api/v1/status` queries device status.
    DeviceStatus,
    /// `GET /api/v1/ota/status` queries OTA status.
    OtaStatus,
    /// `GET /api/v1/boot/jobs/{id}` queries one boot job.
    BootJobStatus {
        /// Boot job identifier extracted from the request path.
        id: &'a str,
    },
    /// `POST /api/v1/serial/continue` continues the serial console binding.
    SerialContinue,
    /// `DELETE /api/v1/serial/bindings/{id}` revokes a serial binding.
    SerialBindingRevoke {
        /// Serial binding identifier extracted from the request path.
        id: &'a str,
    },
    /// `POST /api/v1/ota/confirm` confirms the running OTA trial.
    OtaConfirm,
    /// `PUT /api/v1/ota/image` uploads an OTA image.
    OtaImage,
    /// `POST /api/v1/boot/jobs` creates a boot job.
    BootJobCreate,
    /// `DELETE /api/v1/boot/jobs/{id}` cancels a boot job.
    BootJobCancel {
        /// Boot job identifier extracted from the request path.
        id: &'a str,
    },
    /// `PUT /api/v1/boot/jobs/{id}/{file}` uploads one boot job file.
    BootJobUpload {
        /// Boot job identifier extracted from the request path.
        id: &'a str,
        /// Manifest file selected by the final path segment.
        kind: FileKind,
    },
    /// `POST /api/v1/boot/jobs/{id}/start` starts a boot job.
    BootJobStart {
        /// Boot job identifier extracted from the request path.
        id: &'a str,
    },
    /// A request that does not match a supported control-plane route.
    Unknown,
}

/// Reasons a request fails boot-epoch or OTA-trial admission checks.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum AdmissionError {
    /// The request's boot epoch is missing or does not match the current generation.
    #[error("stale boot epoch")]
    StaleBootEpoch,
    /// The running OTA trial must be confirmed before this mutation is allowed.
    #[error("OTA trial requires confirmation")]
    OtaTrialRequiresConfirmation,
}

impl AdmissionError {
    /// Returns the canonical HTTP status line for this admission failure.
    pub fn status(self) -> &'static str {
        match self {
            Self::StaleBootEpoch | Self::OtaTrialRequiresConfirmation => "409 Conflict",
        }
    }

    /// Returns the canonical JSON response body bytes for this admission failure.
    pub fn body(self) -> &'static [u8] {
        match self {
            Self::StaleBootEpoch => {
                br#"{"code":"boot_epoch_mismatch","message":"boot epoch does not match the current device generation"}"#
            }
            Self::OtaTrialRequiresConfirmation => {
                br#"{"code":"ota_trial_requires_confirmation","message":"OTA trial requires confirmation before boot"}"#
            }
        }
    }

    /// Convert an admission failure to the shared top-level operation error.
    pub fn device_error(self) -> DeviceOperationError {
        match self {
            Self::StaleBootEpoch => operation_error(
                "boot_epoch_mismatch",
                "boot epoch does not match the current device generation",
            ),
            Self::OtaTrialRequiresConfirmation => operation_error(
                "ota_trial_requires_confirmation",
                "OTA trial requires confirmation before boot",
            ),
        }
    }
}

/// Validate the v7 protocol header with the one shared wire contract.
pub fn validate_device_protocol_version(version: Option<&str>) -> Result<(), DeviceOperationError> {
    httpboot_protocol::validate_device_protocol_version_header(version)
}

/// Return whether the request mutates boot, serial or OTA state.
pub fn mutation_requires_device_protocol(method: &str, path: &str) -> bool {
    if method.eq_ignore_ascii_case("GET") {
        return false;
    }
    matches!(
        route(method, path),
        Route::SerialContinue
            | Route::SerialBindingRevoke { .. }
            | Route::OtaConfirm
            | Route::OtaImage
            | Route::BootJobCreate
            | Route::BootJobCancel { .. }
            | Route::BootJobUpload { .. }
            | Route::BootJobStart { .. }
    )
}

/// Apply the protocol header gate before parsing a body or changing state.
pub fn validate_request_protocol(head: &RequestHead) -> Result<(), DeviceOperationError> {
    if mutation_requires_device_protocol(&head.method, &head.path) {
        validate_device_protocol_version(head.header(DEVICE_PROTOCOL_VERSION_HEADER))
    } else {
        Ok(())
    }
}

/// Serialize the canonical top-level device error shape.
pub fn operation_error_json(error: &DeviceOperationError) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(error)
}

/// Commit an already-prepared action only after its response is fully written.
///
/// On failure `on_cancel` receives ownership of the action so backends that
/// require explicit rollback (such as UEFI) can release firmware state before
/// returning, while the original boot job remains reusable.
pub fn commit_after_successful_write_with<T, E, F>(
    write: impl FnOnce() -> Result<(), E>,
    action: T,
    on_cancel: impl FnOnce(T),
    injected_error: Option<F>,
) -> Result<T, E>
where
    F: FnOnce() -> E,
{
    #[cfg(feature = "qemu-fail-202-write")]
    if let Some(injected_error) = injected_error {
        on_cancel(action);
        return Err(injected_error());
    }
    #[cfg(not(feature = "qemu-fail-202-write"))]
    let _ = injected_error;

    match write() {
        Ok(()) => Ok(action),
        Err(error) => {
            on_cancel(action);
            Err(error)
        }
    }
}

/// Commit an already-prepared action only after its response is fully written.
///
/// On failure the action is dropped inside this function, so owned boot
/// execution resources are released while the original job remains reusable.
pub fn commit_after_successful_write<T, E, F>(
    write: impl FnOnce() -> Result<(), E>,
    action: T,
    injected_error: Option<F>,
) -> Result<T, E>
where
    F: FnOnce() -> E,
{
    commit_after_successful_write_with(write, action, drop, injected_error)
}

/// Classify a request into the control-plane operation its backend must run.
pub fn route<'a>(method: &str, path: &'a str) -> Route<'a> {
    const BOOT_JOBS: &str = "/api/v1/boot/jobs/";

    match (method, path) {
        ("GET", "/api/v1/status") => Route::DeviceStatus,
        ("GET", "/api/v1/ota/status") => Route::OtaStatus,
        ("GET", _) => path
            .strip_prefix(BOOT_JOBS)
            .and_then(job_status_id)
            .map_or(Route::Unknown, |id| Route::BootJobStatus { id }),
        ("POST", "/api/v1/serial/continue") => Route::SerialContinue,
        ("POST", "/api/v1/boot/jobs") => Route::BootJobCreate,
        ("POST", "/api/v1/ota/confirm") => Route::OtaConfirm,
        ("POST", _) => path
            .strip_prefix(BOOT_JOBS)
            .and_then(|tail| tail.split_once('/'))
            .filter(|(_, operation)| *operation == "start")
            .map_or(Route::Unknown, |(id, _)| Route::BootJobStart { id }),
        ("DELETE", _) => {
            if let Some(id) = path.strip_prefix("/api/v1/serial/bindings/") {
                return Route::SerialBindingRevoke { id };
            }
            if let Some(tail) = path.strip_prefix(BOOT_JOBS) {
                match tail.split_once('/') {
                    Some((id, "")) => return Route::BootJobCancel { id },
                    None => return Route::BootJobCancel { id: tail },
                    _ => {}
                }
            }
            Route::Unknown
        }
        ("PUT", "/api/v1/ota/image") => Route::OtaImage,
        ("PUT", _) => path
            .strip_prefix(BOOT_JOBS)
            .and_then(|tail| tail.split_once('/'))
            .and_then(|(id, operation)| match operation {
                "kernel" => Some((id, FileKind::Kernel)),
                "initramfs" => Some((id, FileKind::Initramfs)),
                "dtb" => Some((id, FileKind::Dtb)),
                _ => None,
            })
            .map_or(Route::Unknown, |(id, kind)| Route::BootJobUpload {
                id,
                kind,
            }),
        _ => Route::Unknown,
    }
}

fn job_status_id(tail: &str) -> Option<&str> {
    (!tail.is_empty() && !tail.contains('/')).then_some(tail)
}

impl Route<'_> {
    /// Apply the epoch and OTA-trial rules shared by both HTTP backends.
    pub fn check_admission(
        &self,
        request_epoch: Option<&str>,
        current_epoch: &str,
        ota_trial: bool,
    ) -> Result<(), AdmissionError> {
        if matches!(
            self,
            Route::DeviceStatus | Route::OtaStatus | Route::BootJobStatus { .. }
        ) {
            return Ok(());
        }
        if request_epoch != Some(current_epoch) {
            return Err(AdmissionError::StaleBootEpoch);
        }
        if ota_trial
            && !matches!(
                self,
                Route::SerialContinue
                    | Route::SerialBindingRevoke { .. }
                    | Route::OtaConfirm
                    | Route::OtaImage
            )
        {
            return Err(AdmissionError::OtaTrialRequiresConfirmation);
        }
        Ok(())
    }
}

impl RequestHead {
    /// Return the first value of a request header, ignoring ASCII case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Resolves the optional `X-Update-Source` header to an OTA source.
    ///
    /// An absent header selects direct updates, `server` selects server updates,
    /// and any other value is rejected.
    pub fn ota_source(&self) -> Result<OtaSource, &'static str> {
        match self.header("x-update-source") {
            Some("server") => Ok(OtaSource::Server),
            Some(_) => Err("invalid OTA update source"),
            None => Ok(OtaSource::Direct),
        }
    }

    /// Returns the optional `X-Image-Version` header after validating it.
    ///
    /// Returns an error when the value exceeds 96 bytes or contains a character
    /// outside the ASCII graphic range.
    pub fn ota_image_version(&self) -> Result<Option<&str>, &'static str> {
        let version = self.header("x-image-version");
        if version.is_some_and(|value| !valid_image_version(value)) {
            return Err("invalid OTA image version");
        }
        Ok(version)
    }

    /// Decodes the optional `X-Image-SHA256` header into a 32-byte digest.
    ///
    /// Returns `None` when the header is absent or is not 64 hexadecimal characters.
    pub fn ota_image_sha256(&self) -> Option<[u8; 32]> {
        self.header("x-image-sha256").and_then(decode_sha256)
    }

    /// Parses the optional `X-Update-ID` header as canonical hyphenated UUID text.
    ///
    /// Returns `None` when the header is absent or does not contain 36 bytes in
    /// `8-4-4-4-12` hexadecimal form.
    pub fn ota_update_id(&self) -> Option<[u8; 36]> {
        self.header("x-update-id").and_then(parse_update_id)
    }
}

/// Parse one HTTP/1.x header block and return the first byte of its body.
///
/// The parser deliberately accepts neither duplicate single-value control
/// headers nor `Transfer-Encoding`; the two frontends therefore share the same
/// framing contract instead of making different choices about an ambiguous
/// request.
pub fn parse_head(bytes: &[u8]) -> Result<(RequestHead, usize), &'static str> {
    let header_end = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .map(|index| index + 4)
        .ok_or("request header incomplete")?;
    if header_end > MAX_HEADER_BYTES {
        return Err("request header too large");
    }
    let header = core::str::from_utf8(&bytes[..header_end]).map_err(|_| "request is not UTF-8")?;
    let mut lines = header.split("\r\n");
    let first = lines.next().ok_or("missing request line")?;
    let mut words = first.split_ascii_whitespace();
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let version = words.next().unwrap_or_default();
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") || words.next().is_some() {
        return Err("invalid HTTP request");
    }

    let mut headers = Vec::new();
    let mut content_length = None;
    let mut single_value_headers = [false; SINGLE_VALUE_HEADERS.len()];
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').ok_or("invalid HTTP header")?;
        let key = key.trim();
        let value = value.trim();
        if let Some(slot) = single_value_header_slot(key) {
            if single_value_headers[slot] {
                return Err(
                    if SINGLE_VALUE_HEADERS[slot].eq_ignore_ascii_case("content-length") {
                        "duplicate content length"
                    } else {
                        "duplicate request header"
                    },
                );
            }
            single_value_headers[slot] = true;
        }
        if key.eq_ignore_ascii_case("content-length") {
            content_length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| "invalid content length")?,
            );
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err("transfer encoding is unsupported");
        }
        headers.push((key.into(), value.into()));
    }
    Ok((
        RequestHead {
            method: method.into(),
            path: path.into(),
            headers,
            content_length: content_length.unwrap_or(0),
        },
        header_end,
    ))
}

const SINGLE_VALUE_HEADERS: [&str; 8] = [
    "content-length",
    "x-axloader-protocol-version",
    "x-boot-epoch",
    "x-serial-binding",
    "x-image-sha256",
    "x-image-version",
    "x-update-id",
    "x-update-source",
];

fn single_value_header_slot(key: &str) -> Option<usize> {
    SINGLE_VALUE_HEADERS
        .iter()
        .position(|header| key.eq_ignore_ascii_case(header))
}

/// Return the maximum body accepted by one route.
pub fn body_limit(method: &str, path: &str, initramfs_limit: usize) -> usize {
    match route(method, path) {
        Route::SerialContinue | Route::OtaConfirm => MAX_SERIAL_BINDING_BYTES,
        Route::BootJobCreate => MAX_BOOT_MANIFEST_BYTES,
        Route::OtaImage => MAX_IMAGE_BYTES,
        Route::BootJobUpload {
            kind: FileKind::Dtb,
            ..
        } => MAX_HTTP_BOOT_DTB_BYTES,
        Route::BootJobUpload {
            kind: FileKind::Kernel,
            ..
        } => {
            if cfg!(axloader_arceos_direct) {
                MAX_ARM64_KERNEL_BYTES
            } else {
                MAX_IMAGE_BYTES.max(initramfs_limit)
            }
        }
        _ => MAX_IMAGE_BYTES.max(initramfs_limit),
    }
}

/// Validate the declared length and bytes already read from a stream.
pub fn validate_body_length(
    method: &str,
    path: &str,
    declared: usize,
    already_read: usize,
    initramfs_limit: usize,
) -> Result<(), &'static str> {
    if declared > body_limit(method, path, initramfs_limit) {
        return Err(match route(method, path) {
            Route::OtaImage | Route::BootJobUpload { .. } => "image_too_large",
            _ => "invalid_request",
        });
    }
    if already_read > declared {
        return Err("invalid_request");
    }
    Ok(())
}

/// Maps a stable operation error code to its canonical HTTP status line.
///
/// Unrecognized codes map to `400 Bad Request`.
pub fn error_status(error: &str) -> &'static str {
    match error {
        "unknown_boot_job" | "not_found" => "404 Not Found",
        "image_too_large" => "413 Payload Too Large",
        "ota_unavailable" => "503 Service Unavailable",
        "internal_error" => "500 Internal Server Error",
        "boot_job_busy"
        | "boot_epoch_mismatch"
        | "serial_binding_required"
        | "kernel_not_uploaded"
        | "initramfs_not_uploaded"
        | "initramfs_not_requested"
        | "dtb_not_uploaded"
        | "dtb_not_requested"
        | "dtb_unsupported"
        | "ota_trial_requires_confirmation"
        | "ota_state_conflict"
        | "ota_storage_failed"
        | "ota_confirmation_conflict"
        | "serial_binding_conflict" => "409 Conflict",
        "image_size_mismatch"
        | "dtb_prepare_failed"
        | "image_digest_mismatch"
        | "invalid_elf"
        | "elf_machine_mismatch"
        | "efi_entry_missing"
        | "efi_entry_not_executable"
        | "image_load_failed"
        | "handoff_prepare_failed"
        | "image_receive_failed"
        | "invalid_ota_image" => "422 Unprocessable Content",
        "request_header_too_large" => "431 Request Header Fields Too Large",
        _ => "400 Bad Request",
    }
}

/// Parses canonical 36-byte hyphenated UUID text into its ASCII bytes.
///
/// Dashes are required at byte positions 8, 13, 18, and 23; all other positions
/// must contain ASCII hexadecimal digits. Returns `None` for any other input.
pub fn parse_update_id(value: &str) -> Option<[u8; 36]> {
    let bytes: [u8; 36] = value.as_bytes().try_into().ok()?;
    bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        .then_some(bytes)
}

/// Returns whether `value` is a valid OTA image version.
///
/// A valid version is at most 96 bytes and contains only ASCII graphic characters.
pub fn valid_image_version(value: &str) -> bool {
    value.len() <= 96 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
mod tests {
    use alloc::format;

    use httpboot_protocol::{DeviceBootImage, DeviceBootJob};

    use super::*;
    use crate::boot_job::BootJobStore;

    const INITRAMFS_LIMIT: usize = 256 * 1024 * 1024;

    #[derive(Debug)]
    struct DropProbe(alloc::rc::Rc<core::cell::Cell<usize>>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn request_head_rejects_ambiguous_framing() {
        let duplicate =
            b"POST /api/v1/ota/confirm HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\na";
        assert_eq!(parse_head(duplicate), Err("duplicate content length"));
        let transfer = b"POST /api/v1/ota/confirm HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(
            parse_head(transfer),
            Err("transfer encoding is unsupported")
        );
    }

    #[test]
    fn request_head_rejects_duplicate_control_headers_case_insensitively() {
        for header in [
            "x-boot-epoch",
            "x-serial-binding",
            "x-axloader-protocol-version",
            "x-image-sha256",
            "x-image-version",
            "x-update-id",
            "x-update-source",
        ] {
            let request = format!(
                "GET /api/v1/status HTTP/1.1\r\n{header}: first\r\n{}: second\r\n\r\n",
                header.to_ascii_uppercase()
            );
            assert_eq!(
                parse_head(request.as_bytes()).map(|_| ()),
                Err("duplicate request header")
            );
        }

        let server_ota = b"GET /api/v1/status HTTP/1.1\r\nX-Update-ID: \
                           01234567-89ab-cdef-0123-456789abcdef\r\nX-Update-Source: server\r\n\r\n";
        let (head, _) = parse_head(server_ota).unwrap();
        assert_eq!(head.ota_source(), Ok(OtaSource::Server));
        assert!(head.ota_update_id().is_some());

        let repeatable =
            b"GET /api/v1/status HTTP/1.1\r\nx-trace-id: first\r\nX-TRACE-ID: second\r\n\r\n";
        let (head, _) = parse_head(repeatable).unwrap();
        assert_eq!(head.header("X-trace-id"), Some("first"));
    }

    #[test]
    fn route_classifies_backend_operations_and_unknown_requests() {
        assert_eq!(route("GET", "/api/v1/status"), Route::DeviceStatus);
        assert_eq!(route("GET", "/api/v1/ota/status"), Route::OtaStatus);
        assert_eq!(
            route("GET", "/api/v1/boot/jobs/job-1"),
            Route::BootJobStatus { id: "job-1" }
        );
        assert_eq!(route("GET", "/api/v1/boot/jobs/"), Route::Unknown);
        assert_eq!(route("GET", "/api/v1/boot/jobs/job/extra"), Route::Unknown);
        assert_eq!(
            route("DELETE", "/api/v1/serial/bindings/binding-1"),
            Route::SerialBindingRevoke { id: "binding-1" }
        );
        assert_eq!(
            route("DELETE", "/api/v1/boot/jobs/job-1"),
            Route::BootJobCancel { id: "job-1" }
        );
        assert_eq!(
            route("PUT", "/api/v1/boot/jobs/job-1/kernel"),
            Route::BootJobUpload {
                id: "job-1",
                kind: FileKind::Kernel
            }
        );
        assert_eq!(
            route("PUT", "/api/v1/boot/jobs/job-1/initramfs"),
            Route::BootJobUpload {
                id: "job-1",
                kind: FileKind::Initramfs
            }
        );
        assert_eq!(
            route("PUT", "/api/v1/boot/jobs/job-1/dtb"),
            Route::BootJobUpload {
                id: "job-1",
                kind: FileKind::Dtb
            }
        );
        assert_eq!(
            route("POST", "/api/v1/boot/jobs/job-1/start"),
            Route::BootJobStart { id: "job-1" }
        );
        assert_eq!(
            route("POST", "/api/v1/boot/jobs/job-1/unknown"),
            Route::Unknown
        );
        assert_eq!(route("GET", "/api/v1/unknown"), Route::Unknown);
        assert_eq!(route("POST", "/api/v1/status"), Route::Unknown);
    }

    #[test]
    fn route_admission_shares_epoch_and_trial_rules() {
        for selected_route in [
            Route::DeviceStatus,
            Route::OtaStatus,
            Route::BootJobStatus { id: "job-1" },
        ] {
            assert_eq!(
                selected_route.check_admission(Some("stale"), "current", true),
                Ok(())
            );
        }

        for selected_route in [
            Route::SerialContinue,
            Route::SerialBindingRevoke { id: "binding-1" },
            Route::OtaConfirm,
            Route::OtaImage,
        ] {
            assert_eq!(
                selected_route.check_admission(None, "current", false),
                Err(AdmissionError::StaleBootEpoch)
            );
            assert_eq!(
                selected_route.check_admission(Some("current"), "current", true),
                Ok(())
            );
        }

        for selected_route in [Route::BootJobCreate, Route::Unknown] {
            assert_eq!(
                selected_route.check_admission(None, "current", false),
                Err(AdmissionError::StaleBootEpoch)
            );
            assert_eq!(
                selected_route.check_admission(Some("current"), "current", true),
                Err(AdmissionError::OtaTrialRequiresConfirmation)
            );
        }
    }

    #[test]
    fn route_limits_and_pre_read_bytes_share_the_same_contract() {
        let image = serde_json::json!({"size": 1, "sha256": "a".repeat(64)});
        let manifest = serde_json::to_vec(&serde_json::json!({
            "boot_id": "job",
            "kernel": image,
            "initramfs": image,
            "dtb": image,
            "cmdline": "\\".repeat(httpboot_protocol::MAX_HOST_CMDLINE_BYTES),
        }))
        .unwrap();
        let jobs = "/api/v1/boot/jobs";
        assert_eq!(
            validate_body_length("POST", jobs, manifest.len(), 0, INITRAMFS_LIMIT),
            Ok(())
        );
        assert_eq!(
            validate_body_length(
                "POST",
                jobs,
                body_limit("POST", jobs, INITRAMFS_LIMIT) + 1,
                0,
                INITRAMFS_LIMIT,
            ),
            Err("invalid_request")
        );
        assert_eq!(
            body_limit("POST", "/api/v1/serial/continue", INITRAMFS_LIMIT),
            MAX_SERIAL_BINDING_BYTES
        );
        assert_eq!(
            validate_body_length(
                "POST",
                "/api/v1/serial/continue",
                MAX_SERIAL_BINDING_BYTES + 1,
                0,
                INITRAMFS_LIMIT,
            ),
            Err("invalid_request")
        );
        assert_eq!(
            validate_body_length("POST", "/api/v1/boot/jobs", 1, 2, INITRAMFS_LIMIT),
            Err("invalid_request")
        );
        assert_eq!(
            body_limit("PUT", "/api/v1/boot/jobs/job-1/dtb", INITRAMFS_LIMIT),
            MAX_HTTP_BOOT_DTB_BYTES
        );
        assert_eq!(
            validate_body_length(
                "PUT",
                "/api/v1/boot/jobs/job-1/dtb",
                MAX_HTTP_BOOT_DTB_BYTES + 1,
                0,
                INITRAMFS_LIMIT,
            ),
            Err("image_too_large")
        );
        assert_eq!(
            body_limit("PUT", "/api/v1/ota/image", INITRAMFS_LIMIT),
            MAX_IMAGE_BYTES
        );
        assert_eq!(MAX_IMAGE_BYTES, 32 * 1024 * 1024);
        assert_eq!(MAX_ARM64_KERNEL_BYTES, 128 * 1024 * 1024);
        assert_eq!(
            error_status("request_header_too_large"),
            "431 Request Header Fields Too Large"
        );
        assert_eq!(error_status("dtb_not_uploaded"), "409 Conflict");
        assert_eq!(error_status("dtb_not_requested"), "409 Conflict");
        assert_eq!(error_status("dtb_unsupported"), "409 Conflict");
    }

    #[test]
    fn update_ids_and_versions_keep_ota_metadata_bounded() {
        assert!(parse_update_id("01234567-89ab-cdef-0123-456789abcdef").is_some());
        assert!(parse_update_id("01234567-89ab-cdef-0123-456789abcdeg").is_none());
        assert!(valid_image_version("2026.10.13-loongarch"));
        assert!(!valid_image_version("line\nfeed"));
    }

    #[test]
    fn protocol_gate_rejects_every_mutation_before_body_processing() {
        for (method, path) in [
            ("POST", "/api/v1/boot/jobs"),
            ("PUT", "/api/v1/boot/jobs/job/kernel"),
            ("POST", "/api/v1/boot/jobs/job/start"),
            ("DELETE", "/api/v1/boot/jobs/job"),
            ("POST", "/api/v1/serial/continue"),
            ("DELETE", "/api/v1/serial/bindings/id"),
            ("PUT", "/api/v1/ota/image"),
            ("POST", "/api/v1/ota/confirm"),
        ] {
            assert!(mutation_requires_device_protocol(method, path));
            let request = format!("{method} {path} HTTP/1.1\r\nContent-Length: 1\r\n\r\n");
            let (head, _) = parse_head(request.as_bytes()).unwrap();
            assert_eq!(
                validate_request_protocol(&head).unwrap_err().code,
                "unsupported_protocol"
            );
        }

        for (method, path) in [
            ("GET", "/api/v1/status"),
            ("GET", "/api/v1/ota/status"),
            ("GET", "/api/v1/boot/jobs/job"),
        ] {
            assert!(!mutation_requires_device_protocol(method, path));
            let request = format!("{method} {path} HTTP/1.1\r\n\r\n");
            let (head, _) = parse_head(request.as_bytes()).unwrap();
            assert!(validate_request_protocol(&head).is_ok());
        }
    }

    #[test]
    fn protocol_error_has_the_exact_top_level_shape() {
        let error = validate_device_protocol_version(Some("6")).unwrap_err();
        let body: serde_json::Value =
            serde_json::from_slice(&operation_error_json(&error).unwrap()).unwrap();
        assert_eq!(body["code"], "unsupported_protocol");
        assert_eq!(body["message"], "axloader protocol 7 is required");
        assert!(body.get("error").is_none());
    }

    #[test]
    fn response_commit_preserves_ready_job_and_drops_action_on_write_failure() {
        for write_succeeds in [false, true] {
            let manifest = DeviceBootJob {
                boot_id: "ready".into(),
                kernel: DeviceBootImage {
                    size: 1,
                    sha256: "ca358758f6d27e6cf45272937977a748fd88391db679ceda7dc7bf1f005ee879"
                        .into(),
                },
                initramfs: None,
                dtb: None,
                cmdline: None,
            };
            let mut jobs = BootJobStore::default();
            assert!(matches!(jobs.create(manifest, 1, 1), Ok(true)));
            assert!(
                jobs.upload("ready", crate::boot_job::FileKind::Kernel, alloc::vec![7])
                    .is_ok()
            );
            assert_eq!(jobs.status_for("ready").unwrap().phase, "ready");

            let drops = alloc::rc::Rc::new(core::cell::Cell::new(0));
            let result = commit_after_successful_write(
                || {
                    if write_succeeds {
                        Ok(())
                    } else {
                        Err("response write failed")
                    }
                },
                DropProbe(drops.clone()),
                None::<fn() -> &'static str>,
            );
            assert_eq!(jobs.status_for("ready").unwrap().phase, "ready");
            if write_succeeds {
                assert!(result.is_ok());
                assert_eq!(drops.get(), 0);
                drop(result);
                assert_eq!(drops.get(), 1);
            } else {
                assert_eq!(result.unwrap_err(), "response write failed");
                assert_eq!(drops.get(), 1);
            }
        }
    }
}
