//! Unit tests for the remote AArch64 board test runner.

use std::ffi::OsString;

use httpboot_protocol::{DeviceBootImage, DeviceBootJob, MAX_HTTP_BOOT_DTB_BYTES};
use ostool_service::shell_check::{
    ShellCheckEvent, ShellCheckMatcher, normalize_shell_check_steps,
};

use super::*;
use crate::support::fingerprint::sha256_hex;

const SAMPLE_SEED: &str = "0123456789abcdef0123456789abcdef";
const SAMPLE_FILE_SHA: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

fn sample_args() -> ArgsTestBoard {
    ArgsTestBoard {
        board: "orangepi-5-plus".to_owned(),
        transport: BoardTransport::Session,
        server: None,
        port: None,
        board_id: None,
        wait_secs: 300,
        board_config: None,
        device_host: None,
        device_port: 2999,
        kernel: None,
        target_dtb: None,
        overlays: Vec::new(),
        initramfs: None,
        cmdline: None,
        success_regex: None,
    }
}

fn minimal_arm64_image() -> Vec<u8> {
    let mut image = vec![0_u8; 64];
    image[0x00..0x04].copy_from_slice(&0x1400_0001_u32.to_le_bytes());
    image[0x10..0x18].copy_from_slice(&64_u64.to_le_bytes());
    image[0x18..0x20].copy_from_slice(&(1_u64 << 3).to_le_bytes());
    image[0x38..0x3c].copy_from_slice(&0x644d_5241_u32.to_le_bytes());
    image
}

fn minimal_dtb(len: usize) -> Vec<u8> {
    let mut dtb = vec![0_u8; len];
    dtb[0..4].copy_from_slice(&0xd00d_feed_u32.to_be_bytes());
    dtb[4..8].copy_from_slice(&(len as u32).to_be_bytes());
    dtb
}

#[test]
fn configured_boot_file_uses_last_token_before_separator() {
    assert_eq!(
        configured_boot_file("root=/dev/mmcblk0p2 ro"),
        "/etc/hostname"
    );
    assert_eq!(
        configured_boot_file(
            "root=PARTLABEL=rootfs axloader.file=/etc/first axloader.file=/etc/os-release -- \
             axloader.file=/ignored"
        ),
        "/etc/os-release"
    );
}

#[test]
fn session_manifest_is_compact_and_pinned_in_bootargs() {
    let kernel = b"sample-arm64-image-bytes";
    let run_id = "axloader-run-0123456789abcdef";
    let cmdline = payload_cmdline(
        run_id,
        "root=PARTLABEL=boot earlycon=uart8250,mmio32,0xfe660000 axloader.file=/x console=ttyFIQ0 \
         axloader.seed=secret -- console=other",
    );
    let manifest = build_session_manifest(run_id, kernel, None, None, Some(cmdline)).unwrap();
    assert!(!manifest.json.contains(['\r', '\n']));
    assert!(!manifest.json.contains("\"dtb\""));
    assert_eq!(manifest.sha256, sha256_hex(manifest.json.as_bytes()));
    assert_eq!(manifest.kernel_size, kernel.len() as u64);
    assert_eq!(manifest.kernel_sha256, sha256_hex(kernel));

    let decoded: DeviceBootJob = serde_json::from_str(&manifest.json).unwrap();
    assert_eq!(manifest.json, serde_json::to_string(&decoded).unwrap());
    assert_eq!(decoded.boot_id, run_id);
    assert_eq!(decoded.kernel.size, manifest.kernel_size);
    assert_eq!(decoded.kernel.sha256, manifest.kernel_sha256);
    assert_eq!(decoded.dtb, None);
    assert_eq!(decoded.initramfs, None);
    assert_eq!(
        decoded.cmdline.as_deref(),
        Some(
            "earlycon=uart8250,mmio32,0xfe660000 console=ttyFIQ0 \
             axloader.run_id=axloader-run-0123456789abcdef"
        )
    );

    let bootargs = build_session_bootargs(
        "root=PARTLABEL=rootfs axloader.file=/etc/os-release axloader.fetch=old axloader.seed=old \
         -- axloader.fetch=keep",
        SAMPLE_SEED,
        &manifest.sha256,
    )
    .unwrap();
    assert_eq!(
        bootargs,
        format!(
            "root=PARTLABEL=rootfs axloader.file=/etc/os-release axloader.seed={SAMPLE_SEED} \
             axloader.fetch={} -- axloader.fetch=keep",
            manifest.sha256
        )
    );
    assert!(build_session_bootargs("root=/dev/vda", SAMPLE_SEED, "short").is_err());
}

#[test]
fn custom_session_manifest_and_steps_preserve_exact_cmdline_and_stage_siblings() {
    let kernel = minimal_arm64_image();
    let dtb = minimal_dtb(64);
    let initramfs = b"cpio-initramfs-bytes";
    let run_id = "axloader-run-0123456789abcdef";
    let mode = PayloadMode::Custom {
        cmdline: Some("console=ttyS2,1500000 rdinit=/init".to_owned()),
        success_regex: r"(?m)^LINUX_READY$".to_owned(),
    };
    let cmdline = resolve_payload_cmdline(&mode, run_id, "console=ttyFIQ0 earlycon=ignored");
    assert_eq!(
        cmdline.as_deref(),
        Some("console=ttyS2,1500000 rdinit=/init")
    );
    let manifest =
        build_session_manifest(run_id, &kernel, Some(&dtb), Some(initramfs), cmdline).unwrap();
    assert!(!manifest.json.contains(['\r', '\n']));
    assert!(!manifest.json.contains("axloader.run_id="));
    assert_eq!(manifest.sha256, sha256_hex(manifest.json.as_bytes()));

    let decoded: DeviceBootJob = serde_json::from_str(&manifest.json).unwrap();
    assert_eq!(
        decoded.dtb,
        Some(DeviceBootImage {
            size: dtb.len() as u64,
            sha256: sha256_hex(&dtb),
        })
    );
    assert_eq!(
        decoded.initramfs,
        Some(DeviceBootImage {
            size: initramfs.len() as u64,
            sha256: sha256_hex(initramfs),
        })
    );
    assert_eq!(
        decoded.cmdline.as_deref(),
        Some("console=ttyS2,1500000 rdinit=/init")
    );

    let temp = TempDir::new().unwrap();
    let staged = stage_session_files(temp.path(), &kernel, Some(&dtb), Some(initramfs)).unwrap();
    assert_eq!(
        staged,
        vec![
            PathBuf::from("kernel.bin"),
            PathBuf::from("target.dtb"),
            PathBuf::from("initramfs.bin"),
        ]
    );
    assert_eq!(fs::read(temp.path().join("kernel.bin")).unwrap(), kernel);
    assert_eq!(fs::read(temp.path().join("target.dtb")).unwrap(), dtb);
    assert_eq!(
        fs::read(temp.path().join("initramfs.bin")).unwrap(),
        initramfs
    );

    let temp_kernel_only = TempDir::new().unwrap();
    let staged_only = stage_session_files(temp_kernel_only.path(), &kernel, None, None).unwrap();
    assert_eq!(staged_only, vec![PathBuf::from("kernel.bin")]);
    assert!(!temp_kernel_only.path().join("target.dtb").exists());
    assert!(!temp_kernel_only.path().join("initramfs.bin").exists());

    let steps = build_session_steps(
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
        &mode,
        None,
    )
    .unwrap();
    assert_eq!(steps.len(), 6);
    assert_eq!(steps[2].shell_prefix.as_deref(), Some(SESSION_FETCH_PREFIX));
    let expected_cmd = format!("AXFETCH ${{sessionFile:kernel.bin}} {}", manifest.json);
    assert_eq!(steps[2].shell_cmd.as_deref(), Some(expected_cmd.as_str()));
    assert_eq!(
        steps[3].success_regex.as_deref(),
        Some(&[READY_TO_HANDOFF_PATTERN.to_owned()][..])
    );
    assert_eq!(
        steps[4].success_regex.as_deref(),
        Some(&[DEVICES_STOPPED_PATTERN.to_owned()][..])
    );
    assert_eq!(
        steps[5].success_regex.as_deref(),
        Some(&[r"(?m)^LINUX_READY$".to_owned()][..])
    );
}

#[test]
fn session_steps_wire_command_and_inherit_without_rewaiting() {
    let run_id = "axloader-run-deadbeefcafebabe";
    let manifest = build_session_manifest(
        run_id,
        b"kernel-payload",
        None,
        None,
        Some(payload_cmdline(run_id, "")),
    )
    .unwrap();
    let fail = merge_session_fail_regex(&["No ethernet found".to_owned()]);
    assert!(fail.iter().any(|p| p == SESSION_FETCH_ERROR_MARKER));
    let steps = build_session_steps(
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
        &PayloadMode::BuiltinHello,
        Some(fail),
    )
    .unwrap();
    assert_eq!(steps.len(), 7);
    assert_eq!(steps[0].shell_prefix, None);
    assert_eq!(steps[0].shell_cmd, None);
    assert_eq!(steps[1].shell_prefix, None);
    assert_eq!(steps[1].shell_cmd, None);
    assert_eq!(steps[2].shell_prefix.as_deref(), Some(SESSION_FETCH_PREFIX));
    let expected_cmd = format!("AXFETCH ${{sessionFile:kernel.bin}} {}", manifest.json);
    assert_eq!(steps[2].shell_cmd.as_deref(), Some(expected_cmd.as_str()));
    for step in &steps[3..] {
        assert_eq!(step.shell_prefix, None);
        assert_eq!(step.shell_cmd, None);
    }

    let step0_ok = Regex::new(&steps[0].success_regex.as_ref().unwrap()[0]).unwrap();
    let step0_err = Regex::new(&steps[0].success_regex.as_ref().unwrap()[1]).unwrap();
    assert!(step0_ok.is_match(&format!(
        "axloader_file_ok: path=/etc/os-release bytes=12 sha256={SAMPLE_FILE_SHA} volume=disk0p2\n"
    )));
    assert!(!step0_ok.is_match(&format!(
        "axloader_file_ok: path=/etc/os-release-extra bytes=12 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\n"
    )));
    let path = "/boot/my file.dtb  ";
    let line = format!(
        "axloader_file_ok: path={path} bytes=12 sha256={SAMPLE_FILE_SHA} volume=disk0 partition 3 \
         (boot)"
    );
    let gate = Regex::new(&direct::file_proof_pattern(Some(path))).unwrap();
    assert!(gate.is_match(&line));
    assert!(!gate.is_match(&line.replace(".dtb", "Xdtb")));
    assert_eq!(direct::parse_file_proof(&line).unwrap().path, path);
    let trimmed = Regex::new(&direct::file_proof_pattern(Some(path.trim_end()))).unwrap();
    assert!(!trimmed.is_match(&line));
    for (bytes, volume) in [
        (0, " volume=disk0p2"),
        (12, ""),
        (12, " volume=mem0"),
        (12, " volume=disk"),
        (12, "\nvolume=disk0"),
    ] {
        let line = format!(
            "axloader_file_ok: path=/etc/os-release bytes={bytes} \
             sha256={SAMPLE_FILE_SHA}{volume}\n"
        );
        assert!(!step0_ok.is_match(&line), "{line}");
        assert!(
            direct::ConsoleEvidence::parse(&line).file_proof.is_none(),
            "{line}"
        );
    }
    assert!(step0_err.is_match("axloader_file_error: path=/etc/os-release open failed\n"));

    let mut normalized = steps.clone();
    let resolved = normalize_shell_check_steps(&mut normalized, "session test").unwrap();
    let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
    let same_chunk = format!(
        "axloader_file_ok: path=/etc/os-release bytes=12 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\r\nAXLOADER-SERIAL/1 {SAMPLE_SEED}\r\naxloader_fetch_ready\r\n"
    );
    let event = matcher.observe_chunk(same_chunk.as_bytes());
    assert!(matches!(event, ShellCheckEvent::Send(_)));
}

#[test]
fn session_beacon_gate_blocks_stale_partial_and_noisy_lines_before_send() {
    let run_id = "axloader-run-deadbeefcafebabe";
    let stale_seed = "fedcba9876543210fedcba9876543210";
    let manifest = build_session_manifest(
        run_id,
        b"kernel-payload",
        None,
        None,
        Some(payload_cmdline(run_id, "")),
    )
    .unwrap();
    let file_ok = format!(
        "axloader_file_ok: path=/etc/os-release bytes=12 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\r\n"
    );
    let cases = [
        format!("{file_ok}axloader_fetch_ready\r\n"),
        format!("{file_ok}AXLOADER-SERIAL/1 {stale_seed}\r\naxloader_fetch_ready\r\n"),
        format!("{file_ok}noiseAXLOADER-SERIAL/1 {SAMPLE_SEED}\r\naxloader_fetch_ready\r\n"),
        format!("{file_ok}AXLOADER-SERIAL/1 {SAMPLE_SEED} \r\naxloader_fetch_ready\r\n"),
        format!("{file_ok}AXLOADER-SERIAL/1 {SAMPLE_SEED}"),
        format!(
            "{file_ok}{}AXLOADER-SERIAL/1 {SAMPLE_SEED}\r\naxloader_fetch_ready\r\n",
            "x".repeat(3000)
        ),
    ];
    for case in cases {
        let mut steps = build_session_steps(
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
            None,
        )
        .unwrap();
        let resolved = normalize_shell_check_steps(&mut steps, "session gate").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
        let event = matcher.observe_chunk(case.as_bytes());
        assert!(
            !matches!(event, ShellCheckEvent::Send(_)),
            "AXFETCH unexpectedly sent for case: {case:?}"
        );
    }

    let steps = build_session_steps(
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
        &PayloadMode::BuiltinHello,
        None,
    )
    .unwrap();
    let mut cfg = BoardRunConfig {
        http_boot_image_file: Some("Image".into()),
        ..Default::default()
    };
    install_boot_steps(&mut cfg, SAMPLE_SEED, &PayloadMode::BuiltinHello, steps);
    let resolved =
        normalize_shell_check_steps(&mut cfg.shell_check_steps, "session split").unwrap();
    let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
    let stale = format!(
        "axloader_probe_start: {stale_seed}\r\n{file_ok}AXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\r\naxloader_fetch_ready\r\n"
    );
    assert!(!matches!(
        matcher.observe_chunk(stale.as_bytes()),
        ShellCheckEvent::Send(_)
    ));
    let start = format!("axloader_probe_start: {SAMPLE_SEED}\r\n");
    matcher.observe_chunk(start.as_bytes());
    assert!(!matches!(
        matcher.observe_chunk(format!("{file_ok}AXLOADER-SERIAL/1 ").as_bytes()),
        ShellCheckEvent::Send(_)
    ));
    let event =
        matcher.observe_chunk(format!("{SAMPLE_SEED}\r\naxloader_fetch_ready\r\n").as_bytes());
    assert!(matches!(event, ShellCheckEvent::Send(_)));
    assert!(
        build_session_steps(
            "/etc/os-release",
            "BAD-ID",
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
            None,
        )
        .is_err()
    );
}

#[test]
fn direct_capture_uses_only_the_tested_boot_for_live_and_final_checks() {
    let resident = "fedcba9876543210fedcba9876543210";
    let prefix = format!(
        "axloader_file_error: resident\nnetwork_ready: arch=aarch64 ip=10.0.2.10 port=2999 \
         epoch={resident}\nAXLOADER-SERIAL/1 \
         {resident}\r\nready_to_handoff\r\nruntime_handoff_devices_stopped\r\n"
    );
    let live = format!(
        "axloader_file_ok: path=/etc/hostname bytes=42 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\nnetwork_ready: arch=aarch64 ip=10.0.2.15 port=2999 \
         epoch={SAMPLE_SEED}\nAXLOADER-SERIAL/1 {SAMPLE_SEED}\n"
    );
    let capture = Mutex::new(CaptureBuffer {
        bytes: format!("{prefix}axloader_probe_start: {SAMPLE_SEED}\r").into_bytes(),
        start_marker: format!("axloader_probe_start: {SAMPLE_SEED}"),
        overflowed: false,
    });
    assert!(read_capture_bytes(&capture).0.is_empty());
    capture
        .lock()
        .unwrap()
        .bytes
        .extend_from_slice(format!("\n{live}").as_bytes());
    let (ev, _) = parse_capture(&capture);
    assert_eq!(ev.boot_epoch.as_deref(), Some(SAMPLE_SEED));
    assert!(!ev.ready_to_handoff && !ev.devices_stopped);
    let (bytes, _) = read_capture_bytes(&capture);
    assert_eq!(
        serial::poll_matching_beacon(&bytes, SAMPLE_SEED).unwrap(),
        Some(1)
    );

    capture.lock().unwrap().bytes.extend_from_slice(
        b"ready_to_handoff\nruntime_handoff_devices_stopped\nHOST_CMDLINE: axloader.run_id=test\nHello, world!\n",
    );
    let (ev, _) = parse_capture(&capture);
    ev.verify_complete("/etc/hostname", None, "test").unwrap();
    let (bytes, _) = read_capture_bytes(&capture);
    serial::verify_matching_beacon(&bytes, SAMPLE_SEED).unwrap();
    capture
        .lock()
        .unwrap()
        .bytes
        .extend_from_slice(format!("AXLOADER-SERIAL/1 {resident}\n").as_bytes());
    let (bytes, _) = read_capture_bytes(&capture);
    assert!(serial::verify_matching_beacon(&bytes, SAMPLE_SEED).is_err());
}

#[test]
fn session_evidence_enforces_file_proof_fetch_and_handoff() {
    let run_id = "axloader-run-0011223344556677";
    let stale_seed = "fedcba9876543210fedcba9876543210";
    let manifest = build_session_manifest(
        run_id,
        b"kernel-payload",
        None,
        None,
        Some(payload_cmdline(run_id, "")),
    )
    .unwrap();
    let ok_log = format!(
        "axloader_file_ok: path=/etc/os-release bytes=42 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\nAXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\naxloader_fetch_ready\naxloader_fetch_ok: bytes={} \
         sha256={}\nready_to_handoff\nruntime_handoff_devices_stopped\nHOST_CMDLINE: \
         console=ttyS2 axloader.run_id={run_id}\nHello, world!\n",
        manifest.kernel_size, manifest.kernel_sha256
    );
    let marker = format!("axloader_probe_start: {SAMPLE_SEED}");
    let chained = format!(
        "axloader_probe_start: {stale_seed}\naxloader_file_ok: path=/old\nAXLOADER-SERIAL/1 \
         {stale_seed}\r\nready_to_handoff\r\nruntime_handoff_devices_stopped\r\n{marker}\n{ok_log}"
    );
    assert_eq!(
        loader_console(chained.as_bytes(), &marker),
        ok_log.as_bytes()
    );
    assert!(loader_console(ok_log.as_bytes(), &marker).is_empty());
    let ok_ev = direct::ConsoleEvidence::parse(&ok_log);
    verify_session_evidence(
        ok_log.as_bytes(),
        &ok_ev,
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
        &PayloadMode::BuiltinHello,
    )
    .unwrap();

    let wrong_beacon = ok_log.replace(SAMPLE_SEED, stale_seed);
    let wrong_beacon_ev = direct::ConsoleEvidence::parse(&wrong_beacon);
    assert!(
        verify_session_evidence(
            wrong_beacon.as_bytes(),
            &wrong_beacon_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
        )
        .is_err()
    );

    let ambiguous_beacon = format!("AXLOADER-SERIAL/1 {stale_seed}\n{ok_log}");
    let ambiguous_ev = direct::ConsoleEvidence::parse(&ambiguous_beacon);
    assert!(
        verify_session_evidence(
            ambiguous_beacon.as_bytes(),
            &ambiguous_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
        )
        .is_err()
    );

    let missing_beacon = ok_log.replace(&format!("AXLOADER-SERIAL/1 {SAMPLE_SEED}\n"), "");
    let missing_beacon_ev = direct::ConsoleEvidence::parse(&missing_beacon);
    assert!(
        verify_session_evidence(
            missing_beacon.as_bytes(),
            &missing_beacon_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
        )
        .is_err()
    );

    let file_err_log = ok_log.replace(
        &format!(
            "axloader_file_ok: path=/etc/os-release bytes=42 sha256={SAMPLE_FILE_SHA} \
             volume=disk0p2"
        ),
        "axloader_file_error: path=/etc/os-release open failed",
    );
    let file_err_ev = direct::ConsoleEvidence::parse(&file_err_log);
    let err = verify_session_evidence(
        file_err_log.as_bytes(),
        &file_err_ev,
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
        &PayloadMode::BuiltinHello,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("axloader_file_error"));

    let wrong_path_ev = direct::ConsoleEvidence::parse(&ok_log);
    assert!(
        verify_session_evidence(
            ok_log.as_bytes(),
            &wrong_path_ev,
            "/etc/hostname",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
        )
        .is_err()
    );

    let fetch_err_log = format!("{ok_log}axloader_fetch_error: digest mismatch\n");
    let fetch_err_ev = direct::ConsoleEvidence::parse(&fetch_err_log);
    assert!(
        verify_session_evidence(
            fetch_err_log.as_bytes(),
            &fetch_err_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
        )
        .is_err()
    );

    let bad_digest_log = ok_log.replace(&manifest.kernel_sha256, &"f".repeat(64));
    let bad_digest_ev = direct::ConsoleEvidence::parse(&bad_digest_log);
    assert!(
        verify_session_evidence(
            bad_digest_log.as_bytes(),
            &bad_digest_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &PayloadMode::BuiltinHello,
        )
        .is_err()
    );
}

#[test]
fn custom_evidence_requires_success_regex_after_handoff_markers() {
    let run_id = "axloader-run-0011223344556677";
    let mode = PayloadMode::Custom {
        cmdline: None,
        success_regex: r"(?m)^Linux version 6\.".to_owned(),
    };
    let manifest = build_session_manifest(run_id, b"kernel-payload", None, None, None).unwrap();
    let ok_log = format!(
        "axloader_file_ok: path=/etc/os-release bytes=42 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\nAXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\naxloader_fetch_ready\naxloader_fetch_ok: bytes={} \
         sha256={}\nready_to_handoff\nruntime_handoff_devices_stopped\nLinux version 6.12.0\n",
        manifest.kernel_size, manifest.kernel_sha256
    );
    let ok_ev = direct::ConsoleEvidence::parse(&ok_log);
    verify_session_evidence(
        ok_log.as_bytes(),
        &ok_ev,
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
        &mode,
    )
    .unwrap();

    let early_match = format!(
        "Linux version 6.12.0\naxloader_file_ok: path=/etc/os-release bytes=42 \
         sha256={SAMPLE_FILE_SHA} volume=disk0p2\nAXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\naxloader_fetch_ready\naxloader_fetch_ok: bytes={} \
         sha256={}\nready_to_handoff\nruntime_handoff_devices_stopped\n",
        manifest.kernel_size, manifest.kernel_sha256
    );
    let early_ev = direct::ConsoleEvidence::parse(&early_match);
    assert!(
        verify_session_evidence(
            early_match.as_bytes(),
            &early_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &mode,
        )
        .is_err()
    );

    let reversed_stop = format!(
        "axloader_file_ok: path=/etc/os-release bytes=42 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\nAXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\naxloader_fetch_ready\naxloader_fetch_ok: bytes={} \
         sha256={}\nruntime_handoff_devices_stopped\nready_to_handoff\nLinux version 6.12.0\n",
        manifest.kernel_size, manifest.kernel_sha256
    );
    let reversed_ev = direct::ConsoleEvidence::parse(&reversed_stop);
    assert!(
        verify_session_evidence(
            reversed_stop.as_bytes(),
            &reversed_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &mode,
        )
        .is_err()
    );

    let early_fetch_ok = format!(
        "axloader_file_ok: path=/etc/os-release bytes=42 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\naxloader_fetch_ok: bytes={} sha256={}\nAXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\naxloader_fetch_ready\nready_to_handoff\nruntime_handoff_devices_stopped\\
         nLinux version 6.12.0\n",
        manifest.kernel_size, manifest.kernel_sha256
    );
    let early_fetch_ev = direct::ConsoleEvidence::parse(&early_fetch_ok);
    assert!(
        verify_session_evidence(
            early_fetch_ok.as_bytes(),
            &early_fetch_ev,
            "/etc/os-release",
            SAMPLE_SEED,
            run_id,
            &manifest,
            &mode,
        )
        .is_err()
    );

    assert_eq!(
        direct_step_patterns(&mode, run_id),
        vec![
            r"axloader_file_(?:ok|error):".to_owned(),
            READY_TO_HANDOFF_PATTERN.to_owned(),
            DEVICES_STOPPED_PATTERN.to_owned(),
            r"(?m)^Linux version 6\.".to_owned(),
        ]
    );
}

#[test]
fn payload_validation_enforces_flag_contracts_and_image_formats() {
    payload::validate_board_payload_args(&sample_args()).unwrap();

    let mut missing_kernel = sample_args();
    missing_kernel.cmdline = Some("console=ttyS0".to_owned());
    assert!(payload::validate_board_payload_args(&missing_kernel).is_err());

    let mut missing_regex = sample_args();
    missing_regex.kernel = Some(PathBuf::from("Image"));
    assert!(payload::validate_board_payload_args(&missing_regex).is_err());

    let mut missing_base_dtb = missing_regex.clone();
    missing_base_dtb.success_regex = Some("READY".to_owned());
    missing_base_dtb.overlays = vec![PathBuf::from("a.dtbo")];
    assert!(payload::validate_board_payload_args(&missing_base_dtb).is_err());

    let mut bad_regex = missing_regex.clone();
    bad_regex.success_regex = Some("[unclosed".to_owned());
    assert!(payload::validate_board_payload_args(&bad_regex).is_err());

    let mut bad_cmdline = missing_regex.clone();
    bad_cmdline.success_regex = Some("READY".to_owned());
    bad_cmdline.cmdline = Some("console=ttyS0\n".to_owned());
    assert!(payload::validate_board_payload_args(&bad_cmdline).is_err());

    let mut valid_custom = missing_regex;
    valid_custom.success_regex = Some("READY".to_owned());
    valid_custom.target_dtb = Some(PathBuf::from("base.dtb"));
    valid_custom.overlays = vec![PathBuf::from("first.dtbo"), PathBuf::from("second.dtbo")];
    valid_custom.cmdline = Some("console=ttyS2".to_owned());
    payload::validate_board_payload_args(&valid_custom).unwrap();

    let path = Path::new("Image");
    payload::validate_kernel_size(payload::MAX_ARM64_KERNEL_BYTES as u64, path).unwrap();
    assert!(
        payload::validate_kernel_size(payload::MAX_ARM64_KERNEL_BYTES as u64 + 1, path).is_err()
    );
    payload::validate_raw_arm64_image(&minimal_arm64_image(), path).unwrap();
    assert!(payload::validate_raw_arm64_image(b"\x7fELF", path).is_err());
    assert!(payload::validate_raw_arm64_image(&[0x1f, 0x8b, 0x08, 0x00], path).is_err());
    assert!(payload::validate_raw_arm64_image(&[0_u8; 32], path).is_err());
    let mut non_reloc = minimal_arm64_image();
    non_reloc[0x18..0x20].copy_from_slice(&0_u64.to_le_bytes());
    assert!(payload::validate_raw_arm64_image(&non_reloc, path).is_err());

    let dtb_path = Path::new("target.dtb");
    payload::validate_dtb_bytes(&minimal_dtb(64), dtb_path).unwrap();
    assert!(payload::validate_dtb_bytes(&[0_u8; 16], dtb_path).is_err());
    assert!(payload::validate_dtb_bytes(&vec![0_u8; 64], dtb_path).is_err());
    assert!(
        payload::validate_dtb_bytes(&minimal_dtb(MAX_HTTP_BOOT_DTB_BYTES + 1), dtb_path).is_err()
    );

    let overlay_args = payload::build_fdtoverlay_args(
        Path::new("base.dtb"),
        Path::new("merged.dtb"),
        &[PathBuf::from("first.dtbo"), PathBuf::from("second.dtbo")],
    );
    assert_eq!(
        overlay_args,
        vec![
            OsString::from("-i"),
            OsString::from("base.dtb"),
            OsString::from("-o"),
            OsString::from("merged.dtb"),
            OsString::from("first.dtbo"),
            OsString::from("second.dtbo"),
        ]
    );
}
