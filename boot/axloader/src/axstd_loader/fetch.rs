//! Opt-in AArch64 HTTP pull mode authorized by `axloader.fetch=<64 lower hex>`.
//!
//! Reads one bounded `AXFETCH <kernel-url> <manifest-json>` line from the active
//! runtime console, delegates verification and fetch planning to
//! [`axloader::boot_fetch`], downloads the planned files over plain HTTP/1.1,
//! and prepares execution through [`BootBackend`].

use alloc::{format, string::String, vec, vec::Vec};
use std::{
    io::{Read, Write},
    net::{SocketAddrV4, TcpStream},
};

use ax_runtime::{
    console::{self, RxItem},
    serial::RxFlag,
};
pub(super) use axloader::boot_fetch::parse_fetch_bootarg;
use axloader::{
    boot_fetch::{self, FetchUrl, MAX_LINE_BYTES, parse_http_response_head},
    http_control::MAX_HEADER_BYTES,
    http_session::{BodyReadError, BodySource, BootBackend, read_exact_body},
};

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

    let (store, boot_id) = boot_fetch::receive(&line, expected_manifest_sha256, download_file)?;
    let job = store.job(&boot_id).map_err(|error| error.message)?;
    let kernel_len = job.manifest().kernel.size;
    let verified_sha256 = job.manifest().kernel.sha256.to_ascii_lowercase();
    emit_line(&format!(
        "axloader_fetch_ok: bytes={kernel_len} sha256={verified_sha256}\n"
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

fn download_file(url: &FetchUrl, expected_len: usize) -> Result<Vec<u8>, &'static str> {
    let mut stream = TcpStream::connect(SocketAddrV4::new(url.ip(), url.port()))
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
        url.path(),
        url.ip(),
        url.port()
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
            BodyReadError::OutOfMemory => "image buffer allocation failed",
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

struct TcpBodySource<'a>(&'a mut TcpStream);

impl BodySource for TcpBodySource<'_> {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, BodyReadError> {
        self.0
            .read(buf)
            .map_err(|_| BodyReadError::Io("HTTP body read failed"))
    }
}
