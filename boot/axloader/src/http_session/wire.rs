//! Bounded body reading, HTTP/1.1 framing, and JSON response helpers.

use alloc::{format, string::String, vec::Vec};

use httpboot_protocol::{DeviceOperationError, LoaderSerialStatus};

use super::{RequestIo, SessionAction};
use crate::{
    boot_job::{FileKind, operation_error},
    http_control::{error_status, operation_error_json},
};

/// Maximum slice length passed to a single transport read call when receiving
/// a request body.
pub const RECEIVE_WINDOW: usize = 64 * 1024;

/// Transport-level failure encountered while reading a request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyReadError {
    /// The peer closed the connection before `Content-Length` bytes arrived.
    UnexpectedEof,
    /// More bytes arrived than permitted by `Content-Length`.
    Overflow,
    /// Allocating the body buffer failed.
    OutOfMemory,
    /// The underlying transport returned an I/O error.
    Io(&'static str),
}

/// Source of body bytes and progress reporting for [`read_exact_body`].
pub trait BodySource {
    /// Reads up to `buf.len()` bytes, returning `Ok(0)` on EOF.
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, BodyReadError>;

    /// Reports a human-readable upload progress message.
    fn report_progress(&mut self, _message: &str) {}
}

pub(super) struct IoBodySource<'a, IO> {
    pub(super) io: &'a mut IO,
    pub(super) serial: &'a mut LoaderSerialStatus,
}

impl<IO: RequestIo> BodySource for IoBodySource<'_, IO> {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, BodyReadError> {
        self.io.read_chunk(buf, self.serial)
    }

    fn report_progress(&mut self, message: &str) {
        self.io.report_progress(self.serial, message);
    }
}

/// Reads exactly `length` bytes using `initial` followed by bounded `read_chunk` calls.
pub fn read_exact_body(
    length: usize,
    initial: &[u8],
    upload: Option<FileKind>,
    source: &mut impl BodySource,
) -> Result<Vec<u8>, BodyReadError> {
    if initial.len() > length {
        return Err(BodyReadError::Overflow);
    }
    let mut body = Vec::new();
    body.try_reserve_exact(length)
        .map_err(|_| BodyReadError::OutOfMemory)?;
    // Keep the allocation initialized and stable for DMA-backed reads such as UEFI TCP4.
    body.resize(length, 0);
    read_body_into(&mut body, initial, upload, source)?;
    Ok(body)
}

/// Fills caller-owned storage, including the preallocated UEFI DTB scratch area.
pub(super) fn read_body_into(
    body: &mut [u8],
    initial: &[u8],
    upload: Option<FileKind>,
    source: &mut impl BodySource,
) -> Result<(), BodyReadError> {
    let length = body.len();
    body.get_mut(..initial.len())
        .ok_or(BodyReadError::Overflow)?
        .copy_from_slice(initial);
    let mut received = initial.len();
    let mut next_percent = 10_u64;
    let name = upload.map(file_label);
    if let Some(name) = name {
        source.report_progress(&format!("receiving {name} 0% ({length} bytes)"));
    }
    while received < length {
        let end = (received + RECEIVE_WINDOW).min(length);
        let count = source.read_chunk(&mut body[received..end])?;
        if count == 0 {
            return Err(BodyReadError::UnexpectedEof);
        }
        if count > end - received {
            return Err(BodyReadError::Overflow);
        }
        received += count;
        if let Some(name) = name
            && length > 0
        {
            let percent = received as u64 * 100 / length as u64;
            if percent >= next_percent && percent < 100 {
                source.report_progress(&format!("receiving {name} {percent}%"));
                next_percent = (percent / 10 + 1) * 10;
            }
        }
    }
    if let Some(name) = name {
        source.report_progress(&format!("received {name} 100%, verifying SHA-256"));
    }
    Ok(())
}

/// Formats an HTTP/1.1 JSON response header block for `status` and `body_len`.
pub fn format_http_headers(status: &str, body_len: usize) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: \
         {body_len}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

/// Formats a complete HTTP/1.1 JSON response frame.
pub fn format_http_response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format_http_headers(status, body.len());
    bytes.extend_from_slice(body);
    bytes
}

/// Serializes a top-level [`DeviceOperationError`] payload with an internal-error fallback.
pub fn error_response_body(error: &DeviceOperationError) -> Vec<u8> {
    operation_error_json(error).unwrap_or_else(|_| {
        br#"{"code":"internal_error","message":"failed to encode device error"}"#.to_vec()
    })
}

/// Encodes a byte slice as lowercase hexadecimal text.
pub fn hex_encode(bytes: &[u8]) -> String {
    use core::fmt::Write;

    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

pub(super) fn read_control_body<IO: RequestIo>(
    length: usize,
    initial: &[u8],
    serial: &mut LoaderSerialStatus,
    io: &mut IO,
) -> Result<Vec<u8>, &'static str> {
    let mut source = IoBodySource { io, serial };
    read_exact_body(length, initial, None, &mut source).map_err(|error| match error {
        BodyReadError::UnexpectedEof => "request ended before Content-Length bytes",
        BodyReadError::Overflow => "request body exceeds Content-Length",
        BodyReadError::OutOfMemory => "request body allocation failed",
        BodyReadError::Io(reason) => reason,
    })
}

pub(super) fn write_json<T: serde::Serialize, E, IO: RequestIo>(
    io: &mut IO,
    status: &str,
    value: &T,
) -> Result<SessionAction<E>, &'static str> {
    match encode_json(value) {
        Ok(bytes) => {
            io.write_response(status, &bytes)?;
            Ok(SessionAction::None)
        }
        Err(error) => write_error(io, &error),
    }
}

pub(super) fn write_error<E, IO: RequestIo>(
    io: &mut IO,
    error: &DeviceOperationError,
) -> Result<SessionAction<E>, &'static str> {
    let body = error_response_body(error);
    io.write_response(error_status(&error.code), &body)?;
    Ok(SessionAction::None)
}

pub(super) fn encode_json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, DeviceOperationError> {
    serde_json::to_vec(value).map_err(|error| {
        operation_error("internal_error", format!("JSON encoding failed: {error}"))
    })
}

pub(super) fn file_label(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Kernel => "kernel",
        FileKind::Initramfs => "initramfs",
        FileKind::Dtb => "dtb",
    }
}
