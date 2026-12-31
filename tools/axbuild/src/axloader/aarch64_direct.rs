//! Shared AArch64 direct-boot presets, build helpers, bootargs, and console evidence checks.

use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::{Context, bail, ensure};
use regex::Regex;

use crate::{
    arceos::build as arceos_build,
    context::{AppContext, BuildCliArgs, WorkspaceContext},
};

pub(crate) const AARCH64_ARCEOS_DIRECT_TARGET: &str = "aarch64-unknown-none-softfloat";
pub(crate) const HELLOWORLD_PACKAGE: &str = "arceos-helloworld";
pub(crate) const DEFAULT_BOOT_FILE: &str = "/etc/hostname";
const HELLOWORLD_BUILD_CONFIG: &str = "boot/axloader/build-aarch64-helloworld-direct.toml";

/// Supported AArch64 direct-boot axloader presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectPreset {
    QemuAarch64,
    Orangepi5Plus,
    RocRk3568Pc,
}

impl DirectPreset {
    pub(crate) fn parse(name: &str) -> anyhow::Result<Self> {
        match name {
            "qemu-aarch64" => Ok(Self::QemuAarch64),
            "orangepi-5-plus" => Ok(Self::Orangepi5Plus),
            "roc-rk3568-pc" => Ok(Self::RocRk3568Pc),
            _ => bail!(
                "unknown axloader preset `{name}`; expected one of: qemu-aarch64, \
                 orangepi-5-plus, roc-rk3568-pc"
            ),
        }
    }

    pub(crate) fn parse_board(name: &str) -> anyhow::Result<Self> {
        let preset = Self::parse(name)?;
        ensure!(
            preset != Self::QemuAarch64,
            "preset `qemu-aarch64` is a QEMU preset; use `axloader test qemu`"
        );
        Ok(preset)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::QemuAarch64 => "qemu-aarch64",
            Self::Orangepi5Plus => "orangepi-5-plus",
            Self::RocRk3568Pc => "roc-rk3568-pc",
        }
    }

    pub(crate) fn build_config_rel(self) -> &'static str {
        match self {
            Self::QemuAarch64 => "boot/axloader/build-aarch64-qemu.toml",
            Self::Orangepi5Plus => "boot/axloader/build-aarch64-orangepi-5-plus.toml",
            Self::RocRk3568Pc => "boot/axloader/build-aarch64-roc-rk3568-pc.toml",
        }
    }

    pub(crate) fn runtime_config_rel(self) -> &'static str {
        match self {
            Self::QemuAarch64 => "boot/axloader/qemu-aarch64-http.toml",
            Self::Orangepi5Plus => "boot/axloader/board-orangepi-5-plus.toml",
            Self::RocRk3568Pc => "boot/axloader/board-roc-rk3568-pc.toml",
        }
    }
}

/// Artifacts produced by building an AArch64 direct-boot axloader preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedDirectArtifacts {
    pub(crate) elf_path: PathBuf,
    pub(crate) bin_path: PathBuf,
}

/// Build `axloader` using the existing ArceOS build API for the given preset.
pub(crate) async fn build_preset(
    workspace: &WorkspaceContext,
    preset: DirectPreset,
    debug: bool,
) -> anyhow::Result<PreparedDirectArtifacts> {
    let config_path = workspace.root().join(preset.build_config_rel());
    ensure!(
        config_path.is_file(),
        "missing axloader build config at {}",
        config_path.display()
    );
    // EL1 QEMU and both EL2 boards produce files named axloader{,.bin}.
    // A concurrent build must not replace an image between build and use.
    let target = workspace
        .target_dir()
        .join("axbuild/axloader/presets")
        .join(preset.name());
    build_arceos_package(
        workspace.root(),
        &target,
        super::AXLOADER_PACKAGE,
        &config_path,
        debug,
    )
    .await
}

/// Build the second-stage `arceos-helloworld` payload with `cmdline-smoke`.
pub(crate) async fn build_helloworld_payload(
    workspace: &WorkspaceContext,
    debug: bool,
) -> anyhow::Result<PreparedDirectArtifacts> {
    let config_path = workspace.root().join(HELLOWORLD_BUILD_CONFIG);
    ensure!(
        config_path.is_file(),
        "missing helloworld build config at {}",
        config_path.display()
    );
    build_arceos_package(
        workspace.root(),
        workspace.target_dir(),
        HELLOWORLD_PACKAGE,
        &config_path,
        debug,
    )
    .await
}

async fn build_arceos_package(
    root: &Path,
    target_dir: &Path,
    package: &str,
    config_path: &Path,
    debug: bool,
) -> anyhow::Result<PreparedDirectArtifacts> {
    let mut app = AppContext::from_workspace_root(root, Some(target_dir))?;
    app.set_debug_mode(debug)?;
    let cli_args = BuildCliArgs {
        preset: None,
        config: Some(config_path.to_path_buf()),
        package: Some(package.to_owned()),
        arch: None,
        target: Some(AARCH64_ARCEOS_DIRECT_TARGET.to_owned()),
        smp: Some(1),
        debug,
    };
    let (request, _snapshot) = app.prepare_arceos_request(cli_args, None, None)?;
    // Deliberately skip storing the snapshot so caller state is preserved.
    let cargo = arceos_build::load_cargo_config(&request, app.workspace_context())?;
    let elf_path = arceos_build::build_application(&mut app, &request, cargo).await?;
    let bin_path = elf_path.with_extension("bin");
    ensure!(
        bin_path.is_file(),
        "expected binary output at {}",
        bin_path.display()
    );
    Ok(PreparedDirectArtifacts { elf_path, bin_path })
}

/// Generate a fresh 128-bit lowercase hexadecimal seed for `axloader.seed=`.
pub(crate) fn fresh_seed_hex() -> anyhow::Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).context("host random source is unavailable")?;
    Ok(encode_hex(&bytes))
}

/// Build a unique per-run marker embedded into the second kernel command line.
pub(crate) fn fresh_run_id() -> anyhow::Result<String> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).context("host random source is unavailable")?;
    Ok(format!("axloader-run-{}", encode_hex(&bytes)))
}

/// Return the required non-empty `cmdline` value from a runtime TOML config.
pub(crate) fn require_cmdline(cmdline: Option<&str>, config_path: &Path) -> anyhow::Result<String> {
    let cmdline = cmdline
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .with_context(|| {
            format!(
                "missing required non-empty `cmdline` in {}",
                config_path.display()
            )
        })?;
    Ok(cmdline.to_owned())
}

/// Split kernel cmdline tokens at the first `--` separator.
pub(crate) fn split_cmdline(cmdline: &str) -> (Vec<&str>, Vec<&str>) {
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    if let Some(idx) = tokens.iter().position(|token| *token == "--") {
        (tokens[..idx].to_vec(), tokens[idx..].to_vec())
    } else {
        (tokens, Vec::new())
    }
}

/// Construct direct-boot kernel bootargs with `axloader.file=` and a fresh `axloader.seed=`.
///
/// Loader arguments are inserted before any `--` separator, and `axloader.fetch=`
/// is rejected so direct boot cannot silently switch into session fetch mode.
pub(crate) fn build_bootargs(base_cmdline: &str, seed_hex: &str) -> anyhow::Result<String> {
    ensure!(
        seed_hex.len() == 32 && seed_hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "axloader.seed must be 32 hexadecimal characters, got `{seed_hex}`"
    );
    let default_file_arg = format!("axloader.file={DEFAULT_BOOT_FILE}");
    let seed_arg = format!("axloader.seed={seed_hex}");
    let (loader_tokens, tail) = split_cmdline(base_cmdline);
    let mut tokens = Vec::with_capacity(loader_tokens.len() + tail.len() + 2);
    for token in loader_tokens {
        ensure!(
            !token.starts_with("axloader.fetch="),
            "unexpected `axloader.fetch=` in direct-boot cmdline; use `--transport session` for \
             session fetch mode"
        );
        ensure!(
            token != "axloader.file=",
            "empty `axloader.file=` argument in cmdline"
        );
        if !token.starts_with("axloader.seed=") {
            tokens.push(token);
        }
    }
    if !tokens
        .iter()
        .any(|token| token.starts_with("axloader.file="))
    {
        tokens.push(&default_file_arg);
    }
    tokens.push(&seed_arg);
    tokens.extend(tail);
    Ok(tokens.join(" "))
}

/// Parsed file verification marker printed by the direct-boot loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileProof {
    pub(crate) path: String,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

/// Distinct failure classification for console monitoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConsoleFailure {
    RamProbe(String),
    Handoff(String),
    Panic(String),
}

impl ConsoleFailure {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::RamProbe(line) => format!("RAM probe failure detected on console: {line}"),
            Self::Handoff(line) => format!("runtime handoff failure detected on console: {line}"),
            Self::Panic(line) => format!("kernel panic detected on console: {line}"),
        }
    }
}

/// Parsed console evidence across loader boot, v7 handoff, and second-kernel execution.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ConsoleEvidence {
    pub(crate) file_proof: Option<FileProof>,
    pub(crate) file_error: Option<String>,
    pub(crate) network_ready: bool,
    pub(crate) board_ip: Option<Ipv4Addr>,
    pub(crate) boot_epoch: Option<String>,
    pub(crate) ready_to_handoff: bool,
    pub(crate) devices_stopped: bool,
    pub(crate) host_cmdline: Option<String>,
    pub(crate) hello_world: bool,
    pub(crate) failure: Option<ConsoleFailure>,
}

// Session gates require a specific path. Direct and final verification
// capture the path and compare it after parsing. The loader prints exactly
// one space before "bytes="; any preceding whitespace belongs to the path.
pub(super) fn file_proof_pattern(expected_path: Option<&str>) -> String {
    let path = expected_path
        .map(regex::escape)
        .unwrap_or_else(|| r"[^\r\n]+?".into());
    format!(
        r"axloader_file_ok:[ \t]+path=({path}) bytes=([1-9][0-9]*)[ \t]+sha256=([0-9a-fA-F]{{64}})[ \t]+volume=disk[0-9]+(?:p[0-9]+)?(?:[ \t\r\n]|$)"
    )
}

static FILE_PROOF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&file_proof_pattern(None)).expect("static file proof regex"));
static IP_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:ip|ipv4|addr|address)=((?:\d{1,3}\.){3}\d{1,3})\b").expect("static regex")
});
static PLAIN_IP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b((?:\d{1,3}\.){3}\d{1,3})\b").expect("static regex"));
static EPOCH_FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bepoch=([0-9a-fA-F]{32})\b").expect("static regex"));
static RAM_FAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:ram_probe_failed|ram[_ ]probe.*fail|no usable ram|memory probe failed|ram_probe:.*err)\b",
    )
    .expect("static regex")
});
static HANDOFF_FAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:runtime_handoff_failed|arm64_handoff_aborted|handoff_aborted)\b")
        .expect("static regex")
});
static PANIC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bpanic(?:ked)?\b").expect("static regex"));

/// Classify a fatal console line for immediate failure reporting.
pub(crate) fn classify_console_failure(line: &str) -> Option<ConsoleFailure> {
    if RAM_FAIL_RE.is_match(line) {
        Some(ConsoleFailure::RamProbe(line.to_owned()))
    } else if HANDOFF_FAIL_RE.is_match(line) {
        Some(ConsoleFailure::Handoff(line.to_owned()))
    } else if PANIC_RE.is_match(line) {
        Some(ConsoleFailure::Panic(line.to_owned()))
    } else {
        None
    }
}

/// Parse an `axloader_file_ok:` proof line.
pub(crate) fn parse_file_proof(line: &str) -> Option<FileProof> {
    let caps = FILE_PROOF_RE.captures(line)?;
    let bytes = caps[2].parse::<u64>().ok()?;
    Some(FileProof {
        path: caps[1].to_owned(),
        bytes,
        sha256: caps[3].to_ascii_lowercase(),
    })
}

/// Parse IPv4 address and boot epoch only when both appear on the same `network_ready:` line.
pub(crate) fn parse_network_ready_identity(line: &str) -> Option<(Ipv4Addr, String)> {
    if !line.contains("network_ready: arch=aarch64") {
        return None;
    }
    let ip = extract_ipv4(line, &IP_FIELD_RE, None)?;
    let epoch = EPOCH_FIELD_RE.captures(line)?[1].to_ascii_lowercase();
    Some((ip, epoch))
}

impl ConsoleEvidence {
    pub(crate) fn parse(log: &str) -> Self {
        let mut evidence = Self::default();

        for raw_line in log.lines() {
            let line = raw_line.trim_end_matches('\r');
            if evidence.failure.is_none() {
                evidence.failure = classify_console_failure(line);
            }
            if let Some(proof) = parse_file_proof(line) {
                evidence.file_proof = Some(proof);
            }
            if let Some((_, detail)) = line.split_once("axloader_file_error:") {
                evidence.file_error = Some(detail.trim().to_owned());
            }
            if line.contains("network_ready: arch=aarch64") {
                evidence.network_ready = true;
                if let Some((ip, epoch)) = parse_network_ready_identity(line) {
                    evidence.board_ip = Some(ip);
                    evidence.boot_epoch = Some(epoch);
                } else if evidence.board_ip.is_none() {
                    evidence.board_ip = extract_ipv4(line, &IP_FIELD_RE, Some(&PLAIN_IP_RE));
                }
            }
            if evidence.board_ip.is_none()
                && evidence.network_ready
                && line.contains("loader_server:")
            {
                evidence.board_ip = extract_ipv4(line, &IP_FIELD_RE, Some(&PLAIN_IP_RE));
            }
            if line.contains("ready_to_handoff") {
                evidence.ready_to_handoff = true;
            }
            if line.contains("runtime_handoff_devices_stopped") {
                evidence.devices_stopped = true;
            }
            if let Some((_, rest)) = line.split_once("HOST_CMDLINE:") {
                evidence.host_cmdline = Some(rest.trim().to_owned());
            }
            if line.contains("Hello, world!") {
                evidence.hello_world = true;
            }
        }
        evidence
    }

    pub(crate) fn ensure_no_failure(&self) -> anyhow::Result<()> {
        if let Some(failure) = &self.failure {
            bail!("{}", failure.message());
        }
        Ok(())
    }

    pub(crate) fn second_kernel_verified(&self, run_id: &str) -> bool {
        let expected_arg = format!("axloader.run_id={run_id}");
        self.hello_world
            && self
                .host_cmdline
                .as_deref()
                .is_some_and(|cmdline| cmdline.split_whitespace().any(|tok| tok == expected_arg))
    }

    pub(crate) fn verify_loader_handoff(
        &self,
        expected_file_path: &str,
        expected_file_content: Option<(u64, &str)>,
    ) -> anyhow::Result<()> {
        self.ensure_no_failure()?;
        let proof = match self.file_proof.as_ref() {
            Some(proof) => proof,
            None => match self.file_error.as_deref() {
                Some(detail) => bail!(
                    "missing `axloader_file_ok:` console proof (axloader_file_error: {detail})"
                ),
                None => bail!("missing `axloader_file_ok:` console proof"),
            },
        };
        ensure!(
            proof.path == expected_file_path,
            "unexpected file proof path `{}` (expected `{expected_file_path}`)",
            proof.path
        );
        ensure!(proof.bytes > 0, "file proof reported zero bytes");
        if let Some((expected_bytes, expected_sha256)) = expected_file_content {
            ensure!(
                proof.bytes == expected_bytes,
                "file proof byte count mismatch: got {}, expected {expected_bytes}",
                proof.bytes
            );
            ensure!(
                proof.sha256.eq_ignore_ascii_case(expected_sha256),
                "file proof sha256 mismatch: got {}, expected {expected_sha256}",
                proof.sha256
            );
        }
        ensure!(
            self.network_ready,
            "missing `network_ready: arch=aarch64` console marker"
        );
        ensure!(
            self.board_ip.is_some(),
            "missing board IPv4 address on console after `network_ready: arch=aarch64`"
        );
        ensure!(
            self.ready_to_handoff,
            "missing `ready_to_handoff` console marker"
        );
        ensure!(
            self.devices_stopped,
            "missing `runtime_handoff_devices_stopped` console marker"
        );
        Ok(())
    }

    pub(crate) fn verify_complete(
        &self,
        expected_file_path: &str,
        expected_file_content: Option<(u64, &str)>,
        run_id: &str,
    ) -> anyhow::Result<()> {
        self.verify_loader_handoff(expected_file_path, expected_file_content)?;
        ensure!(
            self.second_kernel_verified(run_id),
            "second kernel did not verify HOST_CMDLINE containing `{run_id}` and `Hello, world!`"
        );
        Ok(())
    }
}

fn extract_ipv4(line: &str, keyed: &Regex, plain: Option<&Regex>) -> Option<Ipv4Addr> {
    let candidate = keyed
        .captures(line)
        .or_else(|| plain.and_then(|re| re.captures(line)))
        .map(|caps| caps[1].to_owned())?;
    let ip: Ipv4Addr = candidate.parse().ok()?;
    if ip.is_unspecified() {
        return None;
    }
    Some(ip)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_preset_parsing_and_config_paths_match_contract() {
        let qemu = DirectPreset::parse("qemu-aarch64").unwrap();
        assert_eq!(qemu.name(), "qemu-aarch64");
        assert_eq!(
            qemu.runtime_config_rel(),
            "boot/axloader/qemu-aarch64-http.toml"
        );
        assert!(DirectPreset::parse_board("qemu-aarch64").is_err());

        let opi = DirectPreset::parse_board("orangepi-5-plus").unwrap();
        assert_eq!(opi.name(), "orangepi-5-plus");
        assert_eq!(
            opi.runtime_config_rel(),
            "boot/axloader/board-orangepi-5-plus.toml"
        );

        let roc = DirectPreset::parse_board("roc-rk3568-pc").unwrap();
        assert_eq!(roc.name(), "roc-rk3568-pc");
        assert_eq!(
            roc.runtime_config_rel(),
            "boot/axloader/board-roc-rk3568-pc.toml"
        );
        assert!(DirectPreset::parse("unknown").is_err());
    }

    #[test]
    fn require_cmdline_rejects_missing_or_blank() {
        let path = Path::new("boot/axloader/test.toml");
        assert!(require_cmdline(None, path).is_err());
        assert!(require_cmdline(Some("   "), path).is_err());
        assert_eq!(
            require_cmdline(Some(" root=/dev/vda ro "), path).unwrap(),
            "root=/dev/vda ro"
        );
    }

    #[test]
    fn build_bootargs_handles_seed_separator_and_rejects_fetch() {
        let seed = "0123456789abcdef0123456789abcdef";
        let args = build_bootargs("root=PARTLABEL=rootfs axloader.seed=old", seed).unwrap();
        assert_eq!(
            args,
            format!("root=PARTLABEL=rootfs axloader.file={DEFAULT_BOOT_FILE} axloader.seed={seed}")
        );
        let with_sep = build_bootargs(
            "root=PARTLABEL=rootfs axloader.seed=old -- axloader.file=/ignored",
            seed,
        )
        .unwrap();
        assert_eq!(
            with_sep,
            format!(
                "root=PARTLABEL=rootfs axloader.file={DEFAULT_BOOT_FILE} axloader.seed={seed} -- \
                 axloader.file=/ignored"
            )
        );
        assert!(build_bootargs("root=/dev/vda axloader.fetch=deadbeef", seed).is_err());
        assert!(build_bootargs("root=/dev/vda axloader.file=", seed).is_err());
        assert!(build_bootargs("root=/dev/vda", "too-short").is_err());
    }

    #[test]
    fn fresh_seed_and_run_id_are_unique_hex() {
        let s1 = fresh_seed_hex().unwrap();
        let s2 = fresh_seed_hex().unwrap();
        assert_eq!(s1.len(), 32);
        assert!(s1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(s1, s2);
        let r1 = fresh_run_id().unwrap();
        let r2 = fresh_run_id().unwrap();
        assert!(r1.starts_with("axloader-run-"));
        assert_ne!(r1, r2);
    }

    #[test]
    fn console_evidence_distinguishes_ram_probe_failure_from_success() {
        let failed = ConsoleEvidence::parse(
            "axloader_file_ok: path=/etc/hostname bytes=5 \
             sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\\
             nram_probe_failed: no usable RAM window\n",
        );
        let err = failed.ensure_no_failure().unwrap_err().to_string();
        assert!(err.contains("RAM probe failure"));

        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let ok_log = format!(
            "axloader_file_ok: path=/etc/hostname bytes=5 sha256={sha} volume=disk0 raw \
             device\nnetwork_ready: arch=aarch64 ip=10.0.2.15 mac=52:54:00:12:34:56 \
             port=2999\nready_to_handoff\nruntime_handoff_devices_stopped\nHOST_CMDLINE: \
             axloader.run_id=axloader-run-deadbeef\nHello, world!\n"
        );
        let missing = ConsoleEvidence::parse(&ok_log.replace(" volume=disk0 raw device", ""));
        assert!(
            missing
                .verify_complete("/etc/hostname", Some((5, sha)), "axloader-run-deadbeef")
                .is_err()
        );
        let ok = ConsoleEvidence::parse(&ok_log);
        assert_eq!(ok.board_ip, Some(Ipv4Addr::new(10, 0, 2, 15)));
        ok.verify_complete("/etc/hostname", Some((5, sha)), "axloader-run-deadbeef")
            .unwrap();
    }
}
