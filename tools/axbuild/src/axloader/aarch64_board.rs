//! Remote AArch64 board test runner reusing `AppContext::board_prepared_elf_with_request`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use ostool::{
    board::{RunBoardOptions, config::BoardRunConfig},
    run::ShellCheckStep,
};
use regex::Regex;
use tempfile::TempDir;

use self::payload::{PayloadMode, PreparedPayload};
use super::{
    ArgsTestBoard, BoardTransport, aarch64_direct as direct, serial,
    v7_client::{BootJobPayload, V7Client, boot_job, check_boot_capabilities},
};
use crate::{
    context::{AppContext, WorkspaceContext, board_run_request, new_board_run_request},
    support::{fingerprint::sha256_hex, qemu_output_capture::QemuOutputCaptureGuard},
};

mod payload;

const DEFAULT_TIMEOUT_SECS: u64 = 100;
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
const V7_POLL_INTERVAL: Duration = Duration::from_millis(250);
const V7_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
const SESSION_KERNEL_FILE: &str = "kernel.bin";
const SESSION_DTB_FILE: &str = "target.dtb";
const SESSION_INITRAMFS_FILE: &str = "initramfs.bin";
const SESSION_FETCH_PREFIX: &str = "axloader_fetch_ready";
const SESSION_FETCH_ERROR_MARKER: &str = "axloader_fetch_error";
const FILE_ERROR_PATTERN: &str = r"axloader_file_error:";
const READY_TO_HANDOFF_PATTERN: &str = r"\bready_to_handoff\b";
const DEVICES_STOPPED_PATTERN: &str = r"\bruntime_handoff_devices_stopped\b";
const HELLO_WORLD_PATTERN: &str = r"(?m)^Hello, world![\t ]*\r*\n";
const SESSION_FAIL_PATTERNS: &[&str] = &[
    SESSION_FETCH_ERROR_MARKER,
    r"(?i)\bpanic(?:ked)?\b",
    r"(?i)\b(?:runtime_handoff_failed|arm64_handoff_aborted|handoff_aborted)\b",
    r"(?i)\b(?:ram_probe_failed|no usable ram|memory probe failed)\b",
];

static READY_TO_HANDOFF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(READY_TO_HANDOFF_PATTERN).expect("static regex"));
static DEVICES_STOPPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(DEVICES_STOPPED_PATTERN).expect("static regex"));

#[derive(Default)]
struct CaptureBuffer {
    start_marker: String,
    bytes: Vec<u8>,
    overflowed: bool,
}

struct PreparedBoardRun {
    preset: direct::DirectPreset,
    build_cfg: PathBuf,
    cfg_path: PathBuf,
    cfg: BoardRunConfig,
    base_cmd: String,
    expected_file: String,
    loader_elf: PathBuf,
    payload: PreparedPayload,
    seed: String,
    run_id: String,
    timeout_secs: u64,
    opts: RunBoardOptions,
    board_id: Option<String>,
    wait: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionManifest {
    kernel_size: u64,
    kernel_sha256: String,
    json: String,
    sha256: String,
}

/// Boot axloader on a remote board via `ostool` using session files or direct HTTP v7.
pub(crate) async fn test(workspace: &WorkspaceContext, args: ArgsTestBoard) -> anyhow::Result<()> {
    let transport = args.transport;
    if transport == BoardTransport::Session {
        ensure!(
            args.device_host.is_none(),
            "--device-host is only supported with --transport direct"
        );
    }
    let device_host = args.device_host.clone();
    let device_port = args.device_port;
    let prepared = prepare_board_run(workspace, args).await?;
    match transport {
        BoardTransport::Session => run_session(workspace, prepared).await,
        BoardTransport::Direct => {
            run_direct(workspace, prepared, device_host.as_deref(), device_port).await
        }
    }
}

async fn prepare_board_run(
    workspace: &WorkspaceContext,
    args: ArgsTestBoard,
) -> anyhow::Result<PreparedBoardRun> {
    let preset = direct::DirectPreset::parse_board(&args.board)?;
    let build_cfg = workspace.root().join(preset.build_config_rel());
    let cfg_path = args
        .board_config
        .clone()
        .unwrap_or_else(|| workspace.root().join(preset.runtime_config_rel()));
    let cfg_text = fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read board config {}", cfg_path.display()))?;
    let mut cfg: BoardRunConfig = toml::from_str(&cfg_text)
        .with_context(|| format!("failed to parse board config {}", cfg_path.display()))?;
    ensure!(
        !cfg.board_type.trim().is_empty(),
        "empty `board_type` for `{}`",
        preset.name()
    );
    let timeout_secs = cfg.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS);
    ensure!(timeout_secs > 0, "board timeout must be greater than zero");
    cfg.timeout = Some(timeout_secs);
    let base_cmd = direct::require_cmdline(cfg.boot.cmdline.as_deref(), &cfg_path)?;
    let seed = direct::fresh_seed_hex()?;
    let run_id = direct::fresh_run_id()?;
    match args.transport {
        BoardTransport::Direct => {
            direct::build_bootargs(&base_cmd, &seed)?;
        }
        BoardTransport::Session => {
            ensure!(
                cfg.session_files.is_empty(),
                "board config `{}` defines `session_files`, which conflicts with --transport \
                 session",
                cfg_path.display()
            );
            let (loader_base, tail) = strip_loader_fetch(&base_cmd);
            let mut check = loader_base;
            check.extend(tail);
            direct::build_bootargs(&check.join(" "), &seed)?;
        }
    }
    let custom_payload = if args.kernel.is_some() {
        Some(payload::prepare_custom_payload(&args)?)
    } else {
        payload::validate_board_payload_args(&args)?;
        None
    };
    let expected_file = configured_boot_file(&base_cmd).to_owned();

    let loader = direct::build_preset(workspace, preset, false).await?;
    let payload = match custom_payload {
        Some(payload) => payload,
        None => {
            let hello = direct::build_helloworld_payload(workspace, false).await?;
            let kernel = fs::read(&hello.bin_path)
                .with_context(|| format!("failed to read payload {}", hello.bin_path.display()))?;
            PreparedPayload {
                kernel,
                dtb: None,
                initramfs: None,
                mode: PayloadMode::BuiltinHello,
            }
        }
    };
    let opts = RunBoardOptions {
        board_type: None,
        server: args.server,
        port: args.port,
    };
    Ok(PreparedBoardRun {
        preset,
        build_cfg,
        cfg_path,
        cfg,
        base_cmd,
        expected_file,
        loader_elf: loader.elf_path,
        payload,
        seed,
        run_id,
        timeout_secs,
        opts,
        board_id: args.board_id,
        wait: Duration::from_secs(args.wait_secs),
    })
}

async fn run_session(
    workspace: &WorkspaceContext,
    mut prepared: PreparedBoardRun,
) -> anyhow::Result<()> {
    let cmdline =
        resolve_payload_cmdline(&prepared.payload.mode, &prepared.run_id, &prepared.base_cmd);
    let manifest = build_session_manifest(
        &prepared.run_id,
        &prepared.payload.kernel,
        prepared.payload.dtb.as_deref(),
        prepared.payload.initramfs.as_deref(),
        cmdline,
    )?;
    prepared.cfg.boot.cmdline = Some(build_session_bootargs(
        &prepared.base_cmd,
        &prepared.seed,
        &manifest.sha256,
    )?);
    let fail = merge_session_fail_regex(&prepared.cfg.fail_regex);
    prepared.cfg.fail_regex = fail.clone();
    let steps = build_session_steps(
        &prepared.expected_file,
        &prepared.seed,
        &prepared.run_id,
        &manifest,
        &prepared.payload.mode,
        Some(fail),
    )?;

    let start_marker = install_boot_steps(
        &mut prepared.cfg,
        &prepared.seed,
        &prepared.payload.mode,
        steps,
    );
    let temp = TempDir::new().context("failed to create temporary session file directory")?;
    let staged_files = stage_session_files(
        temp.path(),
        &prepared.payload.kernel,
        prepared.payload.dtb.as_deref(),
        prepared.payload.initramfs.as_deref(),
    )?;
    let request = new_board_run_request(prepared.cfg, prepared.opts)
        .with_allocation(prepared.board_id, prepared.wait)
        .with_session_files(temp.path(), &staged_files)?;

    let mut app = AppContext::from_workspace_root(workspace.root(), Some(workspace.target_dir()))?;
    // Reuse the console tee observer so `axloader_file_error:` can continue through
    // `AXFETCH` network diagnostics while final verification still enforces
    // `axloader_file_ok:`; no direct host HTTP networking is used in session mode.
    let (capture, guard) = install_capture_guard(start_marker)?;
    let board_res = app
        .board_prepared_elf_with_request(prepared.loader_elf, Some(prepared.build_cfg), request)
        .await;
    drop(temp);
    drop(guard); // Drain the tee thread before parsing final console evidence.

    let (raw_bytes, overflowed) = read_capture_bytes(&capture);
    let log = String::from_utf8_lossy(&raw_bytes);
    let ev = direct::ConsoleEvidence::parse(&log);
    let fetch_ok_re = Regex::new(&fetch_ok_pattern(
        manifest.kernel_size,
        &manifest.kernel_sha256,
    ))
    .context("failed to compile expected fetch proof regex")?;
    let serial_ok = serial::verify_matching_beacon(&raw_bytes, &prepared.seed).is_ok();
    let outcome = format_outcome_summary(&ev, &log, &prepared.payload.mode);
    let summary = format!(
        "transport=session file={} file_ok={} file_err={:?} serial_ok={serial_ok} fetch_ok={} \
         ready={} stopped={} {outcome} ovf={overflowed}",
        prepared.expected_file,
        ev.file_proof.is_some(),
        ev.file_error,
        fetch_ok_re.is_match(&log),
        ev.ready_to_handoff,
        ev.devices_stopped,
    );
    if let Err(be) = board_res {
        bail!("board error: {be:#}; {summary}");
    }
    ensure!(
        !overflowed,
        "console capture exceeded {MAX_CAPTURE_BYTES} bytes; {summary}"
    );
    verify_session_evidence(
        &raw_bytes,
        &ev,
        &prepared.expected_file,
        &prepared.seed,
        &prepared.run_id,
        &manifest,
        &prepared.payload.mode,
    )
    .with_context(|| summary.clone())?;
    println!(
        "axloader board {}: passed and lease released ({summary})",
        prepared.preset.name()
    );
    Ok(())
}

async fn run_direct(
    workspace: &WorkspaceContext,
    mut prepared: PreparedBoardRun,
    device_host: Option<&str>,
    device_port: u16,
) -> anyhow::Result<()> {
    prepared.cfg.boot.cmdline = Some(direct::build_bootargs(&prepared.base_cmd, &prepared.seed)?);
    let fail = (!prepared.cfg.fail_regex.is_empty()).then(|| prepared.cfg.fail_regex.clone());
    let mode = prepared.payload.mode.clone();
    let step_patterns = direct_step_patterns(&mode, &prepared.run_id);
    let steps = step_patterns
        .into_iter()
        .map(|re| ShellCheckStep {
            shell_prefix: None,
            shell_cmd: None,
            success_regex: Some(vec![re]),
            fail_regex: fail.clone(),
            timeout: None,
        })
        .collect();
    let start_marker = install_boot_steps(&mut prepared.cfg, &prepared.seed, &mode, steps);
    let request = board_run_request(&prepared.cfg_path, prepared.cfg, prepared.opts)?
        .with_allocation(prepared.board_id, prepared.wait);

    let mut app = AppContext::from_workspace_root(workspace.root(), Some(workspace.target_dir()))?;
    let (capture, guard) = install_capture_guard(start_marker)?;
    let (board_res, v7_res) = {
        let board_fut = app.board_prepared_elf_with_request(
            prepared.loader_elf,
            Some(prepared.build_cfg),
            request,
        );
        let v7_fut = run_v7_flow(
            &capture,
            prepared.payload,
            &prepared.run_id,
            &prepared.base_cmd,
            device_host,
            device_port,
            Duration::from_secs(prepared.timeout_secs),
        );
        tokio::pin!(board_fut);
        tokio::pin!(v7_fut);
        tokio::select! {
            board_res = &mut board_fut => {
                // Allow a short drain on board success; on error drop v7 without masking it.
                let v7_res = if board_res.is_ok() {
                    let waited = tokio::time::timeout(V7_DRAIN_TIMEOUT, &mut v7_fut).await;
                    let timeout_s = V7_DRAIN_TIMEOUT.as_secs();
                    Some(match waited {
                        Ok(res) => res,
                        Err(_) => Err(anyhow::anyhow!("v7 exceeded {timeout_s}s after board exit")),
                    })
                } else {
                    None
                };
                (board_res, v7_res)
            }
            // Always await board completion so the remote board lease is released.
            v7_res = &mut v7_fut => (board_fut.await, Some(v7_res)),
        }
    };

    drop(guard); // Drain the tee thread before parsing final console evidence.
    let (raw_bytes, overflowed) = read_capture_bytes(&capture);
    let log = String::from_utf8_lossy(&raw_bytes);
    let ev = direct::ConsoleEvidence::parse(&log);
    let outcome = format_outcome_summary(&ev, &log, &mode);
    let summary = format!(
        "transport=direct file={} ip={:?} epoch={:?} file_ok={} file_err={:?} ready={} stopped={} \
         {outcome} ovf={overflowed}",
        prepared.expected_file,
        ev.board_ip,
        ev.boot_epoch,
        ev.file_proof.is_some(),
        ev.file_error,
        ev.ready_to_handoff,
        ev.devices_stopped,
    );
    let (epoch, serial_id) = match (board_res, v7_res) {
        (Err(be), Some(Err(ve))) => bail!("board error: {be:#}; v7 error: {ve:#}; {summary}"),
        (Err(be), _) => bail!("board error: {be:#}; {summary}"),
        (Ok(()), Some(Err(ve))) => bail!("v7 error: {ve:#}; {summary}"),
        (Ok(()), None) => bail!("v7 flow produced no result; {summary}"),
        (Ok(()), Some(Ok(identity))) => identity,
    };
    ensure!(
        !overflowed,
        "console capture exceeded {MAX_CAPTURE_BYTES} bytes; {summary}"
    );
    ensure!(
        ev.boot_epoch
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(&epoch)),
        "console boot_epoch {:?} != HTTP v7 epoch `{epoch}`; {summary}",
        ev.boot_epoch
    );
    serial::verify_matching_beacon(&raw_bytes, &serial_id).with_context(|| summary.clone())?;
    verify_direct_evidence(&ev, &log, &prepared.expected_file, &prepared.run_id, &mode)
        .with_context(|| summary.clone())?;
    println!(
        "axloader board {}: passed and lease released ({summary})",
        prepared.preset.name()
    );
    Ok(())
}

fn install_capture_guard(
    start_marker: String,
) -> anyhow::Result<(Arc<Mutex<CaptureBuffer>>, QemuOutputCaptureGuard)> {
    let capture = Arc::new(Mutex::new(CaptureBuffer {
        start_marker,
        ..Default::default()
    }));
    let cb_buf = Arc::clone(&capture);
    // Keep the callback silent and non-blocking; printing here can deadlock the pipe tee.
    let guard = QemuOutputCaptureGuard::install_with_callback(move |chunk| {
        let mut buf = cb_buf.lock().unwrap_or_else(PoisonError::into_inner);
        if buf.overflowed || buf.bytes.len().saturating_add(chunk.len()) > MAX_CAPTURE_BYTES {
            buf.overflowed = true;
        } else {
            buf.bytes.extend_from_slice(chunk);
        }
    })
    .context("failed to install board console output capture")?;
    Ok((capture, guard))
}

fn configured_boot_file(cmdline: &str) -> &str {
    direct::split_cmdline(cmdline)
        .0
        .into_iter()
        .filter_map(|token| token.strip_prefix("axloader.file="))
        .next_back()
        .filter(|path| !path.is_empty())
        .unwrap_or(direct::DEFAULT_BOOT_FILE)
}

fn strip_loader_fetch(base_cmdline: &str) -> (Vec<&str>, Vec<&str>) {
    let (loader_tokens, tail) = direct::split_cmdline(base_cmdline);
    let loader_base = loader_tokens
        .into_iter()
        .filter(|token| !token.starts_with("axloader.fetch="))
        .collect();
    (loader_base, tail)
}

// The board DTB may have no stdout-path. Only pass the explicit console
// settings to the payload, never the loader's root, seed or fetch arguments.
fn payload_cmdline(run_id: &str, base: &str) -> String {
    let mut args = base
        .split_ascii_whitespace()
        .take_while(|t| *t != "--")
        .filter(|t| t.starts_with("earlycon=") || t.starts_with("console="))
        .collect::<Vec<_>>();
    let marker = format!("axloader.run_id={run_id}");
    args.push(&marker);
    args.join(" ")
}

fn resolve_payload_cmdline(mode: &PayloadMode, run_id: &str, base: &str) -> Option<String> {
    match mode {
        PayloadMode::BuiltinHello => Some(payload_cmdline(run_id, base)),
        PayloadMode::Custom { cmdline, .. } => cmdline.clone(),
    }
}

// Custom kernel checks run only after both the handoff and the caller's
// success marker. The built-in probe never forwards commands to its payload.
fn install_boot_steps(
    cfg: &mut BoardRunConfig,
    seed: &str,
    mode: &PayloadMode,
    mut steps: Vec<ShellCheckStep>,
) -> String {
    // Both U-Boot and HTTP Boot pass the seed. Image selection does not
    // identify which loader produced the preceding console output.
    let marker = format!("axloader_probe_start: {seed}");
    steps.insert(
        0,
        ShellCheckStep {
            shell_prefix: None,
            shell_cmd: None,
            success_regex: Some(vec![format!(r"(?m)^{}\r?\n", regex::escape(&marker))]),
            fail_regex: None,
            timeout: None,
        },
    );
    if matches!(mode, PayloadMode::Custom { .. }) {
        steps.append(&mut cfg.shell_check_steps);
    }
    cfg.shell_check_steps = steps;
    marker
}

fn direct_step_patterns(mode: &PayloadMode, run_id: &str) -> Vec<String> {
    match mode {
        PayloadMode::BuiltinHello => {
            vec![host_cmdline_pattern(run_id), HELLO_WORLD_PATTERN.to_owned()]
        }
        PayloadMode::Custom { success_regex, .. } => vec![
            r"axloader_file_(?:ok|error):".to_owned(),
            READY_TO_HANDOFF_PATTERN.to_owned(),
            DEVICES_STOPPED_PATTERN.to_owned(),
            success_regex.clone(),
        ],
    }
}

fn format_outcome_summary(ev: &direct::ConsoleEvidence, log: &str, mode: &PayloadMode) -> String {
    match mode {
        PayloadMode::BuiltinHello => format!("hello={}", ev.hello_world),
        PayloadMode::Custom { success_regex, .. } => {
            format!(
                "success_ok={}",
                verify_post_handoff_regex(log, success_regex).is_ok()
            )
        }
    }
}

fn stage_session_files(
    dir: &Path,
    kernel: &[u8],
    dtb: Option<&[u8]>,
    initramfs: Option<&[u8]>,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut staged = Vec::with_capacity(3);
    fs::write(dir.join(SESSION_KERNEL_FILE), kernel)
        .with_context(|| format!("failed to stage {SESSION_KERNEL_FILE} in session directory"))?;
    staged.push(PathBuf::from(SESSION_KERNEL_FILE));
    if let Some(dtb_bytes) = dtb {
        fs::write(dir.join(SESSION_DTB_FILE), dtb_bytes)
            .with_context(|| format!("failed to stage {SESSION_DTB_FILE} in session directory"))?;
        staged.push(PathBuf::from(SESSION_DTB_FILE));
    }
    if let Some(initramfs_bytes) = initramfs {
        fs::write(dir.join(SESSION_INITRAMFS_FILE), initramfs_bytes).with_context(|| {
            format!("failed to stage {SESSION_INITRAMFS_FILE} in session directory")
        })?;
        staged.push(PathBuf::from(SESSION_INITRAMFS_FILE));
    }
    Ok(staged)
}

fn build_session_manifest(
    run_id: &str,
    kernel: &[u8],
    dtb: Option<&[u8]>,
    initramfs: Option<&[u8]>,
    cmdline: Option<String>,
) -> anyhow::Result<SessionManifest> {
    let job = boot_job(run_id, kernel, dtb, initramfs, cmdline)?;
    let json =
        serde_json::to_string(&job).context("failed to serialize session boot job manifest")?;
    let sha256 = sha256_hex(json.as_bytes());
    Ok(SessionManifest {
        kernel_size: job.kernel.size,
        kernel_sha256: job.kernel.sha256,
        json,
        sha256,
    })
}

fn build_session_bootargs(
    base_cmdline: &str,
    seed_hex: &str,
    manifest_sha256: &str,
) -> anyhow::Result<String> {
    ensure!(
        manifest_sha256.len() == 64 && manifest_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "axloader.fetch must be 64 hexadecimal characters, got `{manifest_sha256}`"
    );
    let (loader_base, tail) = strip_loader_fetch(base_cmdline);
    let mut bootargs = direct::build_bootargs(&loader_base.join(" "), seed_hex)?;
    bootargs.push_str(" axloader.fetch=");
    bootargs.push_str(&manifest_sha256.to_ascii_lowercase());
    for token in tail {
        bootargs.push(' ');
        bootargs.push_str(token);
    }
    Ok(bootargs)
}

fn merge_session_fail_regex(existing: &[String]) -> Vec<String> {
    let mut fail = existing.to_vec();
    for pattern in SESSION_FAIL_PATTERNS {
        if !fail.iter().any(|item| item == pattern) {
            fail.push((*pattern).to_owned());
        }
    }
    fail
}

fn build_session_steps(
    expected_file: &str,
    expected_serial_id: &str,
    run_id: &str,
    manifest: &SessionManifest,
    mode: &PayloadMode,
    fail: Option<Vec<String>>,
) -> anyhow::Result<Vec<ShellCheckStep>> {
    let beacon_pattern = serial::exact_beacon_line_regex(expected_serial_id)?;
    let passive = |patterns: Vec<String>| ShellCheckStep {
        shell_prefix: None,
        shell_cmd: None,
        success_regex: Some(patterns),
        fail_regex: fail.clone(),
        timeout: None,
    };
    let mut steps = vec![
        // Accept `axloader_file_error:` here so network fetch diagnostics still run;
        // post-run verification enforces a valid `axloader_file_ok:` proof for pass.
        passive(vec![
            direct::file_proof_pattern(Some(expected_file)),
            FILE_ERROR_PATTERN.to_owned(),
        ]),
        // Gate `AXFETCH` on the exact complete standalone beacon line after file proof.
        // In `ostool`, passive steps advance inside the same chunk loop, so beacon and
        // `axloader_fetch_ready` arriving together remain race-free.
        passive(vec![beacon_pattern]),
        ShellCheckStep {
            shell_prefix: Some(SESSION_FETCH_PREFIX.to_owned()),
            shell_cmd: Some(format!(
                "AXFETCH ${{sessionFile:{SESSION_KERNEL_FILE}}} {}",
                manifest.json
            )),
            success_regex: Some(vec![fetch_ok_pattern(
                manifest.kernel_size,
                &manifest.kernel_sha256,
            )]),
            fail_regex: fail.clone(),
            timeout: None,
        },
        // Omit `shell_prefix` and `shell_cmd` on trailing steps so ostool keeps
        // matching directly in `WaitingForResult` without re-waiting for a prefix.
        passive(vec![READY_TO_HANDOFF_PATTERN.to_owned()]),
        passive(vec![DEVICES_STOPPED_PATTERN.to_owned()]),
    ];
    match mode {
        PayloadMode::BuiltinHello => {
            steps.push(passive(vec![host_cmdline_pattern(run_id)]));
            steps.push(passive(vec![HELLO_WORLD_PATTERN.to_owned()]));
        }
        PayloadMode::Custom { success_regex, .. } => {
            steps.push(passive(vec![success_regex.clone()]));
        }
    }
    Ok(steps)
}

fn fetch_ok_pattern(kernel_size: u64, kernel_sha256: &str) -> String {
    format!(
        r"axloader_fetch_ok:\s+bytes={kernel_size}\s+sha256={}\b",
        regex::escape(kernel_sha256)
    )
}

fn host_cmdline_pattern(run_id: &str) -> String {
    format!(
        r"(?m)^HOST_CMDLINE:[\t ]*(?:[^\r\n]*[\t ])?axloader\.run_id={}(?:[\t ]+[^\r\n]*)?\r*\n",
        regex::escape(run_id)
    )
}

fn post_handoff_output(log: &str) -> anyhow::Result<&str> {
    let ready = READY_TO_HANDOFF_RE
        .find(log)
        .context("missing `ready_to_handoff` console marker")?;
    let after_ready = &log[ready.end()..];
    let stopped = DEVICES_STOPPED_RE.find(after_ready).context(
        "missing `runtime_handoff_devices_stopped` console marker after `ready_to_handoff`",
    )?;
    Ok(strip_one_line_ending(&after_ready[stopped.end()..]))
}

fn verify_post_handoff_regex(log: &str, pattern: &str) -> anyhow::Result<()> {
    let re = Regex::new(pattern).with_context(|| format!("invalid --success-regex `{pattern}`"))?;
    let tail = post_handoff_output(log)?;
    ensure!(
        re.is_match(tail),
        "console output after `runtime_handoff_devices_stopped` did not match `--success-regex`"
    );
    Ok(())
}

fn strip_one_line_ending(text: &str) -> &str {
    text.strip_prefix("\r\n")
        .or_else(|| text.strip_prefix('\n'))
        .unwrap_or(text)
}

fn verify_direct_evidence(
    ev: &direct::ConsoleEvidence,
    log: &str,
    expected_file: &str,
    run_id: &str,
    mode: &PayloadMode,
) -> anyhow::Result<()> {
    match mode {
        PayloadMode::BuiltinHello => ev.verify_complete(expected_file, None, run_id),
        PayloadMode::Custom { success_regex, .. } => {
            ev.verify_loader_handoff(expected_file, None)?;
            verify_post_handoff_regex(log, success_regex)
        }
    }
}

// Both loaders can probe storage and hand off. Only the requested seed
// identifies the start of this run's evidence.
fn loader_console<'a>(bytes: &'a [u8], marker: &str) -> &'a [u8] {
    let Some(start) = serial::find_standalone_line_offset(bytes, marker.as_bytes()) else {
        return &[];
    };
    let tail = &bytes[start + marker.len()..];
    tail.strip_prefix(b"\r\n")
        .or_else(|| tail.strip_prefix(b"\n"))
        .unwrap_or_default()
}

fn verify_session_evidence(
    raw_bytes: &[u8],
    ev: &direct::ConsoleEvidence,
    expected_file: &str,
    expected_serial_id: &str,
    run_id: &str,
    manifest: &SessionManifest,
    mode: &PayloadMode,
) -> anyhow::Result<()> {
    let log = String::from_utf8_lossy(raw_bytes);
    ev.ensure_no_failure()?;
    ensure!(
        !log.contains(SESSION_FETCH_ERROR_MARKER),
        "console reported `{SESSION_FETCH_ERROR_MARKER}`"
    );
    let fetch_ready_offset =
        serial::find_standalone_line_offset(raw_bytes, SESSION_FETCH_PREFIX.as_bytes());
    let before_fetch_ready = fetch_ready_offset
        .map(|offset| String::from_utf8_lossy(&raw_bytes[..offset]))
        .unwrap_or_else(|| log.clone());
    if !before_fetch_ready
        .lines()
        .filter_map(direct::parse_file_proof)
        .any(|proof| proof.path == expected_file)
    {
        match ev.file_error.as_deref() {
            Some(detail) => bail!(
                "missing valid `axloader_file_ok:` proof for `{expected_file}` \
                 (axloader_file_error: {detail})"
            ),
            None => bail!(
                "missing valid `axloader_file_ok:` proof for `{expected_file}` before \
                 `axloader_fetch_ready`"
            ),
        }
    }
    let fetch_ready_offset =
        fetch_ready_offset.context("missing standalone `axloader_fetch_ready` console line")?;
    serial::verify_matching_beacon_before(raw_bytes, expected_serial_id, fetch_ready_offset)?;
    let fetch_ok_re = Regex::new(&fetch_ok_pattern(
        manifest.kernel_size,
        &manifest.kernel_sha256,
    ))
    .context("failed to compile expected fetch proof regex")?;
    let after_fetch_ready = String::from_utf8_lossy(&raw_bytes[fetch_ready_offset..]);
    let fetch_ok = fetch_ok_re.find(&after_fetch_ready).context(
        "missing matching `axloader_fetch_ok:` console proof after `axloader_fetch_ready`",
    )?;
    let after_fetch_ok = &after_fetch_ready[fetch_ok.end()..];
    match mode {
        PayloadMode::BuiltinHello => {
            let _ = post_handoff_output(after_fetch_ok)?;
            ensure!(
                ev.second_kernel_verified(run_id),
                "second kernel did not verify HOST_CMDLINE containing `{run_id}` and `Hello, \
                 world!`"
            );
        }
        PayloadMode::Custom { success_regex, .. } => {
            verify_post_handoff_regex(after_fetch_ok, success_regex)?;
        }
    }
    Ok(())
}

async fn run_v7_flow(
    capture: &Mutex<CaptureBuffer>,
    payload: PreparedPayload,
    run_id: &str,
    base: &str,
    explicit_host: Option<&str>,
    port: u16,
    run_timeout: Duration,
) -> anyhow::Result<(String, String)> {
    let (board_ip, epoch) = loop {
        let (ev, overflowed) = parse_capture(capture);
        ensure!(
            !overflowed,
            "console capture exceeded {MAX_CAPTURE_BYTES} bytes"
        );
        ev.ensure_no_failure()?;
        // A resident loader may advertise its endpoint before handoff. Only
        // the tested boot's file probe may open the direct v7 flow.
        if (ev.file_proof.is_some() || ev.file_error.is_some())
            && let (Some(ip), Some(epoch)) = (ev.board_ip, ev.boot_epoch)
        {
            break (ip, epoch);
        }
        tokio::time::sleep(V7_POLL_INTERVAL).await;
    };
    let host = explicit_host.map_or_else(|| board_ip.to_string(), str::to_owned);
    let endpoint = format!("http://{host}:{port}");
    println!("axloader board: connecting to v7 endpoint {endpoint}");

    let deadline = Instant::now() + run_timeout;
    let client = V7Client::new(endpoint)?;
    let left = deadline.saturating_duration_since(Instant::now());
    let status = client.wait_ready("aarch64", left).await?;
    check_boot_capabilities(&status, payload.kernel.len(), payload.dtb.is_some())?;
    ensure!(
        status.boot_epoch.eq_ignore_ascii_case(&epoch),
        "HTTP v7 boot_epoch `{}` != console epoch `{epoch}`",
        status.boot_epoch
    );
    let serial_status = serial::require_ready_serial(&status)?;
    let serial_id = serial_status.serial_id.clone();
    ensure!(
        serial_status.binding.is_none(),
        "expected unbound serial state before HTTP v7 mutations, got {:?}",
        serial_status.binding
    );
    let left = deadline.saturating_duration_since(Instant::now());
    wait_for_serial_beacon(capture, &serial_id, &epoch, left).await?;
    client.verify_unbound_status(&epoch, &serial_id).await?;
    let binding = direct::fresh_seed_hex()?;
    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(
        left,
        client.verify_negative_flows(&epoch, &serial_id, &binding),
    )
    .await
    .context("timed out during HTTP v7 negative checks")??;

    let cmdline = resolve_payload_cmdline(&payload.mode, run_id, base);
    let job_payload = BootJobPayload {
        kernel: payload.kernel,
        dtb: payload.dtb,
        initramfs: payload.initramfs,
        cmdline: cmdline.as_deref(),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(
        left,
        client.upload_and_start_payload(&epoch, &serial_id, &binding, run_id, job_payload),
    )
    .await
    .context("timed out during HTTP v7 upload_and_start")??;
    Ok((epoch, serial_id))
}

async fn wait_for_serial_beacon(
    capture: &Mutex<CaptureBuffer>,
    expected_serial_id: &str,
    expected_epoch: &str,
    timeout: Duration,
) -> anyhow::Result<usize> {
    let deadline = Instant::now() + timeout;
    loop {
        let (raw_bytes, overflowed) = read_capture_bytes(capture);
        ensure!(
            !overflowed,
            "console capture exceeded {MAX_CAPTURE_BYTES} bytes"
        );
        let ev = direct::ConsoleEvidence::parse(&String::from_utf8_lossy(&raw_bytes));
        ev.ensure_no_failure()?;
        ensure!(
            ev.boot_epoch
                .as_deref()
                .is_none_or(|e| e.eq_ignore_ascii_case(expected_epoch)),
            "console boot_epoch changed while waiting for serial beacon"
        );
        if let Some(count) = serial::poll_matching_beacon(&raw_bytes, expected_serial_id)? {
            return Ok(count);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for clean standalone serial beacon `{expected_serial_id}`");
        }
        tokio::time::sleep(V7_POLL_INTERVAL).await;
    }
}

fn read_capture_bytes(capture: &Mutex<CaptureBuffer>) -> (Vec<u8>, bool) {
    let buf = capture.lock().unwrap_or_else(PoisonError::into_inner);
    let bytes = loader_console(&buf.bytes, &buf.start_marker);
    (bytes.to_vec(), buf.overflowed)
}

fn parse_capture(capture: &Mutex<CaptureBuffer>) -> (direct::ConsoleEvidence, bool) {
    let (bytes, overflowed) = read_capture_bytes(capture);
    (
        direct::ConsoleEvidence::parse(&String::from_utf8_lossy(&bytes)),
        overflowed,
    )
}

#[cfg(test)]
mod tests;
