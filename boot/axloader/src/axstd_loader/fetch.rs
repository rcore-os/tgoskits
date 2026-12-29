//! Opt-in AArch64 HTTP pull mode authorized by `axloader.fetch=<64 lower hex>`.
//!
//! Reads one bounded `AXFETCH <url> <manifest-json>` line from the active
//! runtime console, checks the manifest SHA-256 against the firmware bootarg
//! before parsing or using the URL, fetches the kernel over plain HTTP/1.1,
//! and delegates job validation and preparation to [`BootJobStore`] and
//! [`BootBackend`].

use alloc::{format, string::String, vec, vec::Vec};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
};

use ax_runtime::{
    console::{self, RxItem},
    serial::RxFlag,
};
use axloader::{
    boot_job::{BootJobStore, FileKind},
    http_control::{MAX_HEADER_BYTES, MAX_IMAGE_BYTES},
    http_session::{BodyReadError, BodySource, BootBackend, read_exact_body},
    integrity,
};
use httpboot_protocol::DeviceBootJob;
use sha2::{Digest, Sha256};

const FETCH_BOOTARG_NAME: &str = "axloader.fetch";
const FETCH_BOOTARG_KEY: &str = "axloader.fetch=";
const WIRE_PREFIX: &str = "AXFETCH";
const MAX_URL_BYTES: usize = 512;
const MAX_LINE_BYTES: usize = WIRE_PREFIX.len() + 1 + MAX_URL_BYTES + 1 + MAX_HEADER_BYTES;

struct FetchUrl {
    ip: Ipv4Addr,
    port: u16,
    path: String,
}

/// Parses an optional `axloader.fetch=<64 lower hex>` token from bootargs.
///
/// Returns `Ok(None)` when absent, preserving normal v7 server mode. Malformed
/// or duplicated tokens return an error so the caller fails closed.
pub(super) fn parse_fetch_bootarg(
    bootargs: Option<&str>,
) -> Result<Option<[u8; 32]>, &'static str> {
    let Some(bootargs) = bootargs else {
        return Ok(None);
    };
    let mut found = None;
    for token in bootargs.split_ascii_whitespace().take_while(|t| *t != "--") {
        if token == FETCH_BOOTARG_NAME {
            return Err("missing axloader.fetch digest");
        }
        let Some(value) = token.strip_prefix(FETCH_BOOTARG_KEY) else {
            continue;
        };
        if found.is_some() {
            return Err("duplicate axloader.fetch bootarg");
        }
        if value.len() != 64
            || !value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("axloader.fetch must be 64 lowercase hex characters");
        }
        found = integrity::decode_sha256(value);
    }
    Ok(found)
}

/// Runs the single-shot pull flow and returns a prepared execution handle.
///
/// Serial input and TCP handles are closed before returning and on errors.
/// Error strings never echo the URL or raw manifest.
pub(super) fn run_pull<B: BootBackend>(
    expected_manifest_sha256: &[u8; 32],
    serial_id: &str,
    backend: &mut B,
) -> Result<B::Execution, String> {
    let input = console::take_input().map_err(|_| "serial input unavailable")?;
    super::active_serial_parameters().ok_or("active serial parameters unavailable")?;
    super::emit_serial_beacon(serial_id)?;
    let line_result = emit_line("axloader_fetch_ready\n").and_then(|()| read_control_line(&input));
    // Release the exclusive RX lease before network I/O or handoff.
    drop(input);
    let line = line_result?;

    let (url_str, manifest_json) = split_control_line(&line)?;
    let actual_manifest_digest: [u8; 32] = Sha256::digest(manifest_json.as_bytes()).into();
    if &actual_manifest_digest != expected_manifest_sha256 {
        return Err(String::from("manifest SHA-256 mismatch"));
    }

    let url = parse_http_ipv4_url(url_str)?;
    let manifest: DeviceBootJob =
        serde_json::from_str(manifest_json).map_err(|_| "invalid boot job manifest JSON")?;
    if manifest.initramfs.is_some() {
        return Err(String::from("pull mode does not accept initramfs"));
    }

    let boot_id = manifest.boot_id.clone();
    let mut store = BootJobStore::default();
    store
        .create(manifest, MAX_IMAGE_BYTES, 0)
        .map_err(|error| error.message)?;
    let expected_len = usize::try_from(
        store
            .descriptor(&boot_id, FileKind::Kernel)
            .map_err(|error| error.message)?
            .size,
    )
    .map_err(|_| "kernel size exceeds usize")?;

    let kernel_bytes = download_kernel(&url, expected_len)?;
    store
        .upload(&boot_id, FileKind::Kernel, kernel_bytes)
        .map_err(|error| error.message)?;
    let job = store.job(&boot_id).map_err(|error| error.message)?;
    let verified_sha256 = job.manifest().kernel.sha256.to_ascii_lowercase();
    emit_line(&format!(
        "axloader_fetch_ok: bytes={expected_len} sha256={verified_sha256}\n"
    ))?;

    let execution = backend.prepare(job).map_err(|error| error.message)?;
    drop(store);
    Ok(execution)
}

/// Emits a complete fail-closed error line and aborts the loader.
pub(super) fn fail_closed(message: &str) -> ! {
    let line = format!("axloader_fetch_error: {message}\n");
    if let Ok(output) = console::output() {
        let _ = output.write_text_all(line.as_bytes());
        let _ = output.drain();
    }
    panic!("axloader_fetch_error: {message}");
}

fn emit_line(line: &str) -> Result<(), &'static str> {
    let output = console::output().map_err(|_| "console output unavailable")?;
    output
        .write_text_all(line.as_bytes())
        .map_err(|_| "console output write failed")?;
    output.drain().map_err(|_| "console output drain failed")
}

fn read_control_line(input: &console::TaskConsoleInput) -> Result<String, &'static str> {
    let mut bytes = Vec::new();
    let mut items = [RxItem::default(); 64];
    loop {
        let count = input
            .read(&mut items)
            .map_err(|_| "serial input read failed")?;
        for item in &items[..count] {
            match *item {
                RxItem::Overrun => return Err("serial RX overrun"),
                RxItem::Byte { flag, .. } if flag != RxFlag::Normal => {
                    return Err("serial RX line error");
                }
                RxItem::Byte {
                    byte: b'\r' | b'\n',
                    ..
                } => {
                    if bytes.is_empty() {
                        return Err("empty control line");
                    }
                    return String::from_utf8(bytes).map_err(|_| "control line is not valid UTF-8");
                }
                RxItem::Byte { byte, .. } => {
                    if byte < 0x20 || byte == 0x7f {
                        return Err("control line contains control character");
                    }
                    if bytes.len() >= MAX_LINE_BYTES {
                        return Err("control line exceeds maximum length");
                    }
                    bytes.push(byte);
                }
            }
        }
    }
}

fn split_control_line(line: &str) -> Result<(&str, &str), &'static str> {
    let mut fields = line.splitn(3, ' ');
    if fields.next() != Some(WIRE_PREFIX) {
        return Err("invalid control line prefix");
    }
    let url = fields
        .next()
        .filter(|v| !v.is_empty())
        .ok_or("missing fetch URL")?;
    let json = fields
        .next()
        .filter(|v| !v.is_empty())
        .ok_or("missing manifest JSON")?;
    Ok((url, json))
}

fn parse_http_ipv4_url(raw: &str) -> Result<FetchUrl, &'static str> {
    if raw.len() > MAX_URL_BYTES || !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid URL characters or length");
    }
    let rest = raw
        .strip_prefix("http://")
        .ok_or("URL must use plain http://")?;
    let slash = rest.find('/').ok_or("URL missing path")?;
    let (authority, path) = rest.split_at(slash);
    if authority.contains(['@', '?', '#', '\\', '[', ']']) || path.contains(['?', '#', '\\']) {
        return Err("URL contains disallowed characters");
    }
    let (host, port_str) = authority.split_once(':').ok_or("URL missing port")?;
    let ip: Ipv4Addr = host.parse().map_err(|_| "URL host must be IPv4")?;
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
        return Err("URL IPv4 address is not allowed");
    }
    if port_str.is_empty()
        || port_str.starts_with('0')
        || !port_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("URL port is invalid");
    }
    let port: u16 = port_str.parse().map_err(|_| "URL port out of range")?;
    Ok(FetchUrl {
        ip,
        port,
        path: String::from(path),
    })
}

fn download_kernel(url: &FetchUrl, expected_len: usize) -> Result<Vec<u8>, &'static str> {
    let mut stream = TcpStream::connect(SocketAddrV4::new(url.ip, url.port))
        .map_err(|_| "HTTP connect failed")?;
    let result = fetch_over_stream(&mut stream, url, expected_len);
    // Close the socket on every path before returning to the caller.
    let _ = stream.shutdown();
    drop(stream);
    result
}

fn fetch_over_stream(
    stream: &mut TcpStream,
    url: &FetchUrl,
    expected_len: usize,
) -> Result<Vec<u8>, &'static str> {
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
        url.path, url.ip, url.port
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|_| "HTTP request write failed")?;
    let (head_buf, header_end) = read_response_headers(stream)?;
    parse_http_response_head(&head_buf[..header_end], expected_len)?;
    let mut source = TcpBodySource(stream);
    read_exact_body(expected_len, &head_buf[header_end..], None, &mut source).map_err(|error| {
        match error {
            BodyReadError::UnexpectedEof => "HTTP body ended before Content-Length",
            BodyReadError::Overflow => "HTTP body exceeds Content-Length",
            BodyReadError::OutOfMemory => "kernel buffer allocation failed",
            BodyReadError::Io(reason) => reason,
        }
    })
}

fn read_response_headers(stream: &mut TcpStream) -> Result<(Vec<u8>, usize), &'static str> {
    let mut buf = vec![0_u8; MAX_HEADER_BYTES + 1];
    let mut used = 0;
    loop {
        if used >= MAX_HEADER_BYTES {
            return Err("HTTP response header exceeds limit");
        }
        let count = stream
            .read(&mut buf[used..])
            .map_err(|_| "HTTP header read failed")?;
        if count == 0 {
            return Err("HTTP response ended before headers completed");
        }
        if count > buf.len() - used {
            return Err("HTTP header read overflow");
        }
        used += count;
        if let Some(index) = buf[..used].windows(4).position(|part| part == b"\r\n\r\n") {
            let header_end = index + 4;
            if header_end > MAX_HEADER_BYTES {
                return Err("HTTP response header exceeds limit");
            }
            buf.truncate(used);
            return Ok((buf, header_end));
        }
    }
}

fn parse_http_response_head(head: &[u8], expected_len: usize) -> Result<(), &'static str> {
    let text = core::str::from_utf8(head).map_err(|_| "HTTP response header is not UTF-8")?;
    let mut lines = text.split("\r\n");
    let mut status_parts = lines
        .next()
        .ok_or("missing HTTP status line")?
        .splitn(3, ' ');
    let version = status_parts.next().unwrap_or_default();
    let status = status_parts.next().unwrap_or_default();
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") || status != "200" {
        return Err("HTTP response status is not 200");
    }
    if let Some(reason) = status_parts.next()
        && reason.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err("HTTP status reason contains control character");
    }

    let mut content_length = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        if line.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("HTTP header contains control character");
        }
        let (key, value) = line.split_once(':').ok_or("malformed HTTP header")?;
        let (key, value) = (key.trim(), value.trim());
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err("HTTP transfer-encoding is rejected");
        }
        if key.eq_ignore_ascii_case("location") {
            return Err("HTTP redirect is rejected");
        }
        if key.eq_ignore_ascii_case("content-encoding") && !value.eq_ignore_ascii_case("identity") {
            return Err("HTTP content-encoding is rejected");
        }
        if key.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err("duplicate HTTP content-length");
            }
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid HTTP content-length");
            }
            content_length = Some(value.parse().map_err(|_| "HTTP content-length overflow")?);
        }
    }
    if content_length != Some(expected_len) {
        return Err("HTTP content-length mismatch");
    }
    Ok(())
}

struct TcpBodySource<'a>(&'a mut TcpStream);

impl BodySource for TcpBodySource<'_> {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, BodyReadError> {
        self.0
            .read(buf)
            .map_err(|_| BodyReadError::Io("HTTP body read failed"))
    }
}
