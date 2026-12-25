//! Provision AIC8800 vendor firmware blobs into `OUT_DIR` at build time.
//!
//! `src/firmware/mod.rs` `include_bytes!`s the firmware from `OUT_DIR`, so
//! the blobs never need to live in the crate source / package tarball. This
//! keeps firmware out of the package while allowing a clean `cargo build` to
//! provision it without a workspace `cargo xtask` side effect. The first build
//! requires network access unless a verified local cache is supplied.
//!
//! Resolution order for each blob (first hit wins):
//!   1. `OUT_DIR/firmware/<name>` — a verified output from an earlier run.
//!   2. `$AIC8800_FIRMWARE_DIR/<name>` — explicit local cache / offline mirror.
//!   3. `drivers/net/aic8800/firmware/<name>` — optional in-tree cache for
//!      offline builds.
//!   4. download over HTTPS by default. With `AIC8800_FIRMWARE_OFFLINE=1`,
//!      only a local mirror at `AIC8800_FIRMWARE_SOCKET` (Unix) may fill misses.
//!
//! Every blob is verified byte-for-byte against its pinned SHA-256 before being
//! copied into `OUT_DIR`, regardless of which source it came from.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

struct Manifest {
    base: &'static str,
    files: BTreeMap<&'static str, &'static str>,
}

fn manifest() -> Result<Manifest, String> {
    let mut lines = include_str!("firmware.sha256").lines();
    let base = lines
        .next()
        .and_then(|line| line.strip_prefix("# "))
        .ok_or("missing firmware URL")?;
    let (repo, commit) = base
        .strip_prefix("https://raw.githubusercontent.com/")
        .and_then(|path| path.rsplit_once('/'))
        .ok_or("invalid firmware URL")?;
    let valid_path = |path: &str| {
        path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    };
    let valid_hex = |value: &str, len: usize| {
        value.len() == len
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    if !valid_path(repo)
        || repo.split('/').count() != 2
        || !valid_hex(commit, 40)
        || lines.clone().next().is_none()
    {
        return Err(
            "firmware.sha256 requires a repository, a pinned commit and firmware files".into(),
        );
    }
    // Validate the entire list before writing anything into the flat output directory.
    let mut names = BTreeSet::new();
    let mut files = BTreeMap::new();
    for line in lines {
        let (digest, path) = line
            .split_once("  ")
            .ok_or("invalid firmware checksum entry")?;
        if !valid_path(path)
            || !path.ends_with(".bin")
            || !valid_hex(digest, 64)
            || !names.insert(basename(path))
        {
            return Err(format!(
                "invalid or duplicate firmware entry in firmware.sha256: {path}"
            ));
        }
        files.insert(path, digest);
    }
    Ok(Manifest { base, files })
}

fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn main() -> Result<(), String> {
    let pins = manifest()?;
    let fw_out =
        PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR not set")?).join("firmware");
    std::fs::create_dir_all(&fw_out)
        .map_err(|e| format!("failed to create {}: {e}", fw_out.display()))?;
    let env_dir = std::env::var_os("AIC8800_FIRMWARE_DIR").map(PathBuf::from);
    let offline = std::env::var("AIC8800_FIRMWARE_OFFLINE").as_deref() == Ok("1");
    let in_tree = Path::new(env!("CARGO_MANIFEST_DIR")).join("firmware");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=firmware.sha256");
    println!("cargo:rerun-if-env-changed=AIC8800_FIRMWARE_DIR");
    println!("cargo:rerun-if-env-changed=AIC8800_FIRMWARE_OFFLINE");
    println!("cargo:rerun-if-env-changed=AIC8800_FIRMWARE_SOCKET");

    for (path, digest) in pins.files {
        let name = basename(path);
        let dest = fw_out.join(name);
        // Missing optional mirrors would invalidate every incremental build.
        // Track the actual include_bytes! input to repair damage or deletion.
        println!("cargo:rerun-if-changed={}", dest.display());
        if read_if_matches(&dest, digest).is_some() {
            continue;
        }
        let local = env_dir
            .as_ref()
            .and_then(|d| read_if_matches(&d.join(name), digest))
            .or_else(|| read_if_matches(&in_tree.join(name), digest));
        let bytes = match local {
            Some(bytes) => bytes,
            None if offline => offline_firmware(name, digest)?,
            None => {
                let url = format!("{}/{path}", pins.base);
                download(&url, digest)?
            }
        };
        std::fs::write(&dest, bytes)
            .map_err(|e| format!("failed to write {}: {e}", dest.display()))?;
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Read `path` and return its bytes if they match `expected_sha256`.
fn read_if_matches(path: &Path, expected_sha256: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    (sha256_hex(&bytes) == expected_sha256).then_some(bytes)
}

/// Download a blob from the pinned upstream commit and verify its digest.
fn download(url: &str, digest: &str) -> Result<Vec<u8>, String> {
    let mut resp = ureq::get(url)
        .call()
        .map_err(|e| format!("failed to GET {url}: {e}"))?;
    let bytes = resp
        .body_mut()
        .read_to_vec()
        .map_err(|e| format!("failed to read body of {url}: {e}"))?;
    let actual = sha256_hex(&bytes);
    if actual != digest {
        return Err(format!(
            "firmware sha256 mismatch at {url}: expected {digest}, got {actual}"
        ));
    }
    Ok(bytes)
}

/// Request one pinned digest, never an arbitrary URL. EOF terminates the reply.
#[cfg(unix)]
fn request_blob(path: &Path, digest: &str) -> std::io::Result<Vec<u8>> {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::Duration,
    };

    // Apply the same size limit as ureq's read_to_vec().
    const LIMIT: u64 = 10 * 1024 * 1024;
    let mut socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(Duration::from_secs(60)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    writeln!(socket, "{digest}")?;
    let mut bytes = Vec::new();
    socket.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT || sha256_hex(&bytes) != digest {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing or invalid response from firmware mirror",
        ));
    }
    Ok(bytes)
}

fn offline_firmware(name: &str, digest: &str) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("AIC8800_FIRMWARE_SOCKET") {
        return request_blob(Path::new(&path), digest)
            .map_err(|e| format!("failed to fetch {name} from local mirror: {e}"));
    }
    Err(format!(
        "AIC8800_FIRMWARE_OFFLINE=1: missing or invalid firmware {name} ({digest}). Provide a \
         verified copy in AIC8800_FIRMWARE_DIR."
    ))
}
