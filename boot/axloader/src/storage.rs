//! Strictly read-only diagnostic file probe for the AArch64 direct loader.
//!
//! Parses `root=` and optional `axloader.file=` tokens from bootargs, opens the
//! matching physical volume with `VolumeAccess::ReadOnly` and no journal
//! replay, hashes one regular file in bounded chunks, closes all handles, and
//! reports the result without aborting network boot on failure.

use alloc::{
    format,
    string::{String, ToString},
    vec,
};

use ax_fs_ng::{
    FsContext, bootargs,
    file::{OpenOptions, OpenResult},
    root::{RootRequest, RootSelector, open_readonly_volume},
};
use sha2::{Digest, Sha256};

const DEFAULT_PROBE_PATH: &str = "/etc/hostname";
const PROBE_ARG_PREFIX: &str = "axloader.file=";
const READ_CHUNK_BYTES: usize = 4096;
const MAX_PROBE_FILE_BYTES: u64 = 16 * 1024 * 1024;

struct ProbeRequest {
    selector: RootSelector,
    path: String,
}

struct ProbeReport {
    volume: String,
    path: String,
    bytes: u64,
    sha256: String,
}

/// Probes the requested regular file on a strictly read-only physical volume.
///
/// Errors are reported on the console and never prevent network startup.
pub fn inspect() {
    let args = ax_plat::boot::bootargs();
    if let Some(seed) = args.and_then(axloader::http_session::parse_axloader_seed) {
        let id = axloader::http_session::hex_encode(&seed);
        let marker = format!("\naxloader_probe_start: {id}\n");
        ax_runtime::console::output()
            .and_then(|output| output.write_text_all(marker.as_bytes()))
            .expect("write file probe start");
    }
    let line = match probe_file(args) {
        Ok(report) => format!(
            "axloader_file_ok: path={} bytes={} sha256={} volume={}\n",
            report.path, report.bytes, report.sha256, report.volume
        ),
        Err(detail) => format!("axloader_file_error: {detail}\n"),
    };
    // Queue a complete line so asynchronous block logs cannot split its fields.
    ax_runtime::console::output()
        .and_then(|output| output.write_text_all(line.as_bytes()))
        .expect("write file probe result");
}

fn probe_file(cmdline: Option<&str>) -> Result<ProbeReport, String> {
    let request = parse_probe_request(cmdline)?;
    let (volume, context) = open_readonly_volume(&request.selector)
        .map_err(|error| format!("path={} volume open failed: {error:?}", request.path))?;
    let (bytes, digest) = hash_regular_file(&context, &request.path)
        .map_err(|detail| format!("path={} volume={volume} {detail}", request.path))?;
    // Release the unpublished read-only mount before reporting completion.
    drop(context);
    Ok(ProbeReport {
        volume,
        path: request.path,
        bytes,
        sha256: axloader::http_session::hex_encode(&digest),
    })
}

fn parse_probe_request(cmdline: Option<&str>) -> Result<ProbeRequest, String> {
    let path = parse_target_path(cmdline)?;
    let root = RootRequest::parse_bootargs(cmdline)
        .map_err(|error| format!("path={path} invalid root= bootarg: {error:?}"))?
        .ok_or_else(|| format!("path={path} missing root= bootarg"))?;
    // Always ignore rw/ro from bootargs; the loader probe never writes.
    Ok(ProbeRequest {
        selector: root.selector,
        path,
    })
}

fn parse_target_path(cmdline: Option<&str>) -> Result<String, String> {
    let selected = bootargs::tokens(cmdline.unwrap_or(""))
        .into_iter()
        .take_while(|token| token != "--")
        .filter_map(|token| token.strip_prefix(PROBE_ARG_PREFIX).map(String::from))
        .last();
    let path = selected.unwrap_or_else(|| DEFAULT_PROBE_PATH.to_string());
    if path.is_empty()
        || !path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\0')
        || path.split('/').any(|component| component == "..")
    {
        return Err(format!("invalid {PROBE_ARG_PREFIX} path {path:?}"));
    }
    Ok(path)
}

fn hash_regular_file(context: &FsContext, path: &str) -> Result<(u64, [u8; 32]), String> {
    let file = OpenOptions::new()
        .read(true)
        .no_follow(true)
        .open(context, path)
        .and_then(OpenResult::into_file)
        .map_err(|error| format!("open failed: {error:?}"))?;
    if !file.location().is_file() {
        return Err("not a regular file".to_string());
    }

    let mut buffer = vec![0u8; READ_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    loop {
        let read = file
            .read_at(&mut buffer[..], offset)
            .map_err(|error| format!("read failed at offset {offset}: {error:?}"))?;
        if read == 0 {
            break;
        }
        offset = offset
            .checked_add(read as u64)
            .ok_or_else(|| "file offset overflow".to_string())?;
        if offset > MAX_PROBE_FILE_BYTES {
            return Err(format!("file exceeds {MAX_PROBE_FILE_BYTES} bytes"));
        }
        hasher.update(&buffer[..read]);
    }
    drop(file);

    if offset == 0 {
        return Err("empty file".to_string());
    }
    Ok((offset, hasher.finalize().into()))
}
