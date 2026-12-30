//! Platform-neutral HTTP pull manifest validation, URL parsing, and fetch planning.
//!
//! Parses the optional `axloader.fetch=<64 lower hex>` bootarg, verifies the
//! manifest SHA-256 before parsing the URL or manifest JSON, builds the bounded
//! fetch plan for the kernel and any requested sibling `target.dtb` /
//! `initramfs.bin` files, and validates HTTP/1.x response headers.

extern crate alloc;

use alloc::{format, string::String, vec::Vec};
use core::net::Ipv4Addr;

use httpboot_protocol::{DeviceBootJob, MAX_HTTP_BOOT_INITRAMFS_BYTES};
use sha2::{Digest, Sha256};

use crate::{
    boot_job::{BootJobStore, FileKind, operation_error},
    http_control::{MAX_ARM64_KERNEL_BYTES, MAX_HEADER_BYTES},
    integrity,
};

const FETCH_BOOTARG_NAME: &str = "axloader.fetch";
const FETCH_BOOTARG_KEY: &str = "axloader.fetch=";
const WIRE_PREFIX: &str = "AXFETCH";
const KERNEL_FILE_NAME: &str = "kernel.bin";
const DTB_FILE_NAME: &str = "target.dtb";
const INITRAMFS_FILE_NAME: &str = "initramfs.bin";
const MAX_URL_BYTES: usize = 512;

/// Maximum length in bytes of a single `AXFETCH <kernel-url> <manifest-json>` line.
pub const MAX_LINE_BYTES: usize = WIRE_PREFIX.len() + 1 + MAX_URL_BYTES + 1 + MAX_HEADER_BYTES;

/// Validated plain HTTP IPv4 URL for fetching a boot image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchUrl {
    ip: Ipv4Addr,
    port: u16,
    path: String,
}

impl FetchUrl {
    /// Returns the validated IPv4 host address.
    pub fn ip(&self) -> Ipv4Addr {
        self.ip
    }

    /// Returns the validated TCP port number.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns the validated request path.
    pub fn path(&self) -> &str {
        &self.path
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FetchItem {
    kind: FileKind,
    url: FetchUrl,
    expected_len: usize,
}

/// Parses an optional `axloader.fetch=<64 lower hex>` token from bootargs.
///
/// Returns `Ok(None)` when absent, preserving normal v7 server mode. Malformed
/// or duplicated tokens return an error so the caller fails closed.
pub fn parse_fetch_bootarg(bootargs: Option<&str>) -> Result<Option<[u8; 32]>, &'static str> {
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

/// Validates one pull control line, downloads the planned files, and returns
/// the populated store together with the active boot job identifier.
///
/// The manifest SHA-256 is verified before parsing or using the URL. Error
/// messages never echo the URL or raw manifest.
pub fn receive<F>(
    line: &str,
    expected_manifest_sha256: &[u8; 32],
    download: F,
) -> Result<(BootJobStore, String), String>
where
    F: FnMut(&FetchUrl, usize) -> Result<Vec<u8>, &'static str>,
{
    if line.len() > MAX_LINE_BYTES {
        return Err(String::from("control line exceeds maximum length"));
    }
    let (url_str, manifest_json) = split_control_line(line)?;
    let actual_manifest_digest: [u8; 32] = Sha256::digest(manifest_json.as_bytes()).into();
    if &actual_manifest_digest != expected_manifest_sha256 {
        return Err(String::from("manifest SHA-256 mismatch"));
    }

    let url = parse_http_ipv4_url(url_str)?;
    let manifest: DeviceBootJob =
        serde_json::from_str(manifest_json).map_err(|_| "invalid boot job manifest JSON")?;

    let boot_id = manifest.boot_id.clone();
    let mut store = BootJobStore::default();
    store
        .create(
            manifest,
            MAX_ARM64_KERNEL_BYTES,
            MAX_HTTP_BOOT_INITRAMFS_BYTES,
        )
        .map_err(|error| error.message)?;
    let plan = build_fetch_plan(&store, &boot_id, &url)?;
    fetch_plan_into_store(&mut store, &boot_id, &plan, download)?;
    Ok((store, boot_id))
}

/// Validates an HTTP/1.x response header block for an exact `expected_len` body.
///
/// Requires status `200`, rejects control characters, redirects,
/// `Transfer-Encoding`, non-identity `Content-Encoding`, and duplicate or
/// mismatched `Content-Length` headers.
pub fn parse_http_response_head(head: &[u8], expected_len: usize) -> Result<(), &'static str> {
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

fn build_fetch_plan(
    store: &BootJobStore,
    boot_id: &str,
    kernel_url: &FetchUrl,
) -> Result<Vec<FetchItem>, String> {
    let manifest = store
        .job(boot_id)
        .map_err(|error| error.message)?
        .manifest();
    let mut items = Vec::with_capacity(3);
    items.push(FetchItem {
        kind: FileKind::Kernel,
        url: kernel_url.clone(),
        expected_len: descriptor_len(store, boot_id, FileKind::Kernel)?,
    });
    if manifest.dtb.is_some() {
        items.push(FetchItem {
            kind: FileKind::Dtb,
            url: sibling_url(kernel_url, DTB_FILE_NAME)?,
            expected_len: descriptor_len(store, boot_id, FileKind::Dtb)?,
        });
    }
    if manifest.initramfs.is_some() {
        items.push(FetchItem {
            kind: FileKind::Initramfs,
            url: sibling_url(kernel_url, INITRAMFS_FILE_NAME)?,
            expected_len: descriptor_len(store, boot_id, FileKind::Initramfs)?,
        });
    }
    Ok(items)
}

fn descriptor_len(store: &BootJobStore, boot_id: &str, kind: FileKind) -> Result<usize, String> {
    let size = store
        .descriptor(boot_id, kind)
        .map_err(|error| error.message)?
        .size;
    usize::try_from(size).map_err(|_| String::from("image size exceeds usize"))
}

fn sibling_url(kernel_url: &FetchUrl, file_name: &str) -> Result<FetchUrl, &'static str> {
    let prefix = kernel_url
        .path
        .strip_suffix(KERNEL_FILE_NAME)
        .filter(|path| path.ends_with('/'))
        .ok_or("kernel URL must end with /kernel.bin when fetching extra files")?;
    let mut path = String::with_capacity(prefix.len() + file_name.len());
    path.push_str(prefix);
    path.push_str(file_name);
    if path.contains(['?', '#', '\\']) || !path.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("derived sibling URL contains disallowed characters");
    }
    if format!("http://{}:{}{}", kernel_url.ip, kernel_url.port, path).len() > MAX_URL_BYTES {
        return Err("derived sibling URL exceeds maximum length");
    }
    Ok(FetchUrl {
        ip: kernel_url.ip,
        port: kernel_url.port,
        path,
    })
}

fn fetch_plan_into_store<F>(
    store: &mut BootJobStore,
    boot_id: &str,
    plan: &[FetchItem],
    mut download: F,
) -> Result<(), String>
where
    F: FnMut(&FetchUrl, usize) -> Result<Vec<u8>, &'static str>,
{
    for item in plan {
        let bytes = match download(&item.url, item.expected_len) {
            Ok(bytes) => bytes,
            Err(reason) => {
                let _ = store.fail(boot_id, operation_error("image_receive_failed", reason));
                return Err(String::from(reason));
            }
        };
        store
            .upload(boot_id, item.kind, bytes)
            .map_err(|error| error.message)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
