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
//!   4. download from the pinned upstream commit over HTTPS.
//!
//! Every blob is verified byte-for-byte against its pinned SHA-256 before being
//! copied into `OUT_DIR`, regardless of which source it came from.

use std::path::{Path, PathBuf};

/// The CI image and the standalone driver use the same source pin and checksums.
const MANIFEST: &str = include_str!("firmware.sha256");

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
fn download(url: &str, sha256: &str) -> Vec<u8> {
    let mut resp = ureq::get(url)
        .call()
        .unwrap_or_else(|e| panic!("failed to GET {url}: {e}"));
    let bytes = resp
        .body_mut()
        .read_to_vec()
        .unwrap_or_else(|e| panic!("failed to read body of {url}: {e}"));
    let actual = sha256_hex(&bytes);
    assert!(
        actual == sha256,
        "firmware sha256 mismatch: expected {sha256}, got {actual} (from {url})"
    );
    bytes
}

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let fw_out = out_dir.join("firmware");
    std::fs::create_dir_all(&fw_out)
        .unwrap_or_else(|e| panic!("failed to create {}: {e}", fw_out.display()));

    // Optional explicit cache / offline mirror.
    let env_dir = std::env::var("AIC8800_FIRMWARE_DIR")
        .ok()
        .map(PathBuf::from);
    // Optional in-tree cache for offline builds.
    let in_tree = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("firmware");

    let mut lines = MANIFEST.lines();
    let base_url = lines
        .next()
        .and_then(|line| line.strip_prefix("# "))
        .expect("firmware URL");
    for entry in lines {
        let (sha256, remote_path) = entry.split_once("  ").expect("firmware checksum and path");
        let (_, name) = remote_path.rsplit_once('/').expect("firmware filename");
        println!("cargo:rerun-if-changed=firmware/{name}");
        let dest = fw_out.join(name);
        if read_if_matches(&dest, sha256).is_some() {
            continue;
        }

        // 2. explicit cache dir, 3. in-tree dir, else 4. download.
        let bytes = env_dir
            .as_ref()
            .and_then(|d| read_if_matches(&d.join(name), sha256))
            .or_else(|| read_if_matches(&in_tree.join(name), sha256))
            .unwrap_or_else(|| download(&format!("{base_url}/{remote_path}"), sha256));

        std::fs::write(&dest, &bytes)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", dest.display()));
    }

    // Re-run only when the build script, the manifest, or the cache env changes.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=AIC8800_FIRMWARE_DIR");
    println!("cargo:rerun-if-changed=firmware.sha256");
}
