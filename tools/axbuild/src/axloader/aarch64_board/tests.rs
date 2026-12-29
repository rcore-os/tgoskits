//! Unit tests for the remote AArch64 board test runner.

use ostool_service::shell_check::{
    ShellCheckEvent, ShellCheckMatcher, normalize_shell_check_steps,
};

use super::*;

const SAMPLE_SEED: &str = "0123456789abcdef0123456789abcdef";
const SAMPLE_FILE_SHA: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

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
    let manifest = build_session_manifest(
        run_id,
        kernel,
        "root=PARTLABEL=boot earlycon=uart8250,mmio32,0xfe660000 axloader.file=/x console=ttyFIQ0 \
         axloader.seed=secret -- console=other",
    )
    .unwrap();
    assert!(!manifest.json.contains(['\r', '\n']));
    assert_eq!(manifest.sha256, sha256_hex(manifest.json.as_bytes()));
    assert_eq!(manifest.kernel_size, kernel.len() as u64);
    assert_eq!(manifest.kernel_sha256, sha256_hex(kernel));

    let decoded: DeviceBootJob = serde_json::from_str(&manifest.json).unwrap();
    assert_eq!(manifest.json, serde_json::to_string(&decoded).unwrap());
    assert_eq!(decoded.boot_id, run_id);
    assert_eq!(decoded.kernel.size, manifest.kernel_size);
    assert_eq!(decoded.kernel.sha256, manifest.kernel_sha256);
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
fn session_steps_wire_command_and_inherit_without_rewaiting() {
    let run_id = "axloader-run-deadbeefcafebabe";
    let manifest = build_session_manifest(run_id, b"kernel-payload", "").unwrap();
    let fail = merge_session_fail_regex(&["No ethernet found".to_owned()]);
    assert!(fail.iter().any(|p| p == SESSION_FETCH_ERROR_MARKER));
    let steps = build_session_steps(
        "/etc/os-release",
        SAMPLE_SEED,
        run_id,
        &manifest,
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
    assert!(!step0_ok.is_match(&format!(
        "axloader_file_ok: path=/etc/os-release bytes=0 sha256={SAMPLE_FILE_SHA} volume=disk0p2\n"
    )));
    assert!(!step0_ok.is_match(&format!(
        "axloader_file_ok: path=/etc/os-release bytes=12 sha256={SAMPLE_FILE_SHA} volume=mem0\n"
    )));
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
    let manifest = build_session_manifest(run_id, b"kernel-payload", "").unwrap();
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
        let mut steps =
            build_session_steps("/etc/os-release", SAMPLE_SEED, run_id, &manifest, None).unwrap();
        let resolved = normalize_shell_check_steps(&mut steps, "session gate").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
        let event = matcher.observe_chunk(case.as_bytes());
        assert!(
            !matches!(event, ShellCheckEvent::Send(_)),
            "AXFETCH unexpectedly sent for case: {case:?}"
        );
    }

    let mut steps =
        build_session_steps("/etc/os-release", SAMPLE_SEED, run_id, &manifest, None).unwrap();
    let resolved = normalize_shell_check_steps(&mut steps, "session split").unwrap();
    let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
    assert!(!matches!(
        matcher.observe_chunk(format!("{file_ok}AXLOADER-SERIAL/1 ").as_bytes()),
        ShellCheckEvent::Send(_)
    ));
    let event =
        matcher.observe_chunk(format!("{SAMPLE_SEED}\r\naxloader_fetch_ready\r\n").as_bytes());
    assert!(matches!(event, ShellCheckEvent::Send(_)));
    assert!(build_session_steps("/etc/os-release", "BAD-ID", run_id, &manifest, None).is_err());
}

#[test]
fn session_evidence_enforces_file_proof_fetch_and_handoff() {
    let run_id = "axloader-run-0011223344556677";
    let stale_seed = "fedcba9876543210fedcba9876543210";
    let manifest = build_session_manifest(run_id, b"kernel-payload", "").unwrap();
    let ok_log = format!(
        "axloader_file_ok: path=/etc/os-release bytes=42 sha256={SAMPLE_FILE_SHA} \
         volume=disk0p2\nAXLOADER-SERIAL/1 \
         {SAMPLE_SEED}\naxloader_fetch_ready\naxloader_fetch_ok: bytes={} \
         sha256={}\nready_to_handoff\nruntime_handoff_devices_stopped\nHOST_CMDLINE: \
         console=ttyS2 axloader.run_id={run_id}\nHello, world!\n",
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
        )
        .is_err()
    );
}
