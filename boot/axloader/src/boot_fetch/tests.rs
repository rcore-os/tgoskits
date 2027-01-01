use alloc::{format, string::String, vec};

use httpboot_protocol::{DeviceBootImage, DeviceBootJob, MAX_HTTP_BOOT_INITRAMFS_BYTES};
use sha2::{Digest, Sha256};

use super::{
    DTB_FILE_NAME, FetchUrl, INITRAMFS_FILE_NAME, MAX_LINE_BYTES, build_fetch_plan,
    fetch_plan_into_store, parse_fetch_bootarg, parse_http_ipv4_url, parse_http_response_head,
    receive, sibling_url,
};
use crate::{
    boot_job::{BootJobStore, FileKind},
    http_control::MAX_ARM64_KERNEL_BYTES,
    http_session::hex_encode,
};

fn desc(bytes: &[u8]) -> DeviceBootImage {
    DeviceBootImage {
        size: bytes.len() as u64,
        sha256: hex_encode(&Sha256::digest(bytes)),
    }
}

#[test]
fn parse_fetch_bootarg_accepts_lower_hex_and_rejects_malformed_or_duplicate() {
    let hex = "ab".repeat(32);
    assert_eq!(parse_fetch_bootarg(None), Ok(None));
    assert_eq!(parse_fetch_bootarg(Some("console=ttyS0")), Ok(None));
    assert_eq!(
        parse_fetch_bootarg(Some(&format!(
            "console=ttyS0 axloader.fetch={hex} -- axloader.fetch=bad"
        ))),
        Ok(Some([0xab; 32]))
    );
    let upper = format!("axloader.fetch={}", "AB".repeat(32));
    let duplicate = format!("axloader.fetch={hex} axloader.fetch={hex}");
    for bad in ["axloader.fetch", "axloader.fetch=abcd", &upper, &duplicate] {
        assert!(parse_fetch_bootarg(Some(bad)).is_err());
    }
}

#[test]
fn receive_verifies_digest_before_url_and_downloads_full_plan() {
    let kernel = b"kern";
    let dtb = b"dtb";
    let initramfs = b"init";
    let json = format!(
        r#"{{"boot_id":"pull","kernel":{{"size":{},"sha256":"{}"}},"dtb":{{"size":{},"sha256":"{}"}},"initramfs":{{"size":{},"sha256":"{}"}}}}"#,
        kernel.len(),
        hex_encode(&Sha256::digest(kernel)),
        dtb.len(),
        hex_encode(&Sha256::digest(dtb)),
        initramfs.len(),
        hex_encode(&Sha256::digest(initramfs)),
    );
    let digest: [u8; 32] = Sha256::digest(json.as_bytes()).into();

    let wrong_digest = [0_u8; 32];
    let bad_url_line = format!("AXFETCH http://127.0.0.1:80/kernel.bin {json}");
    let mut called = false;
    let err = receive(&bad_url_line, &wrong_digest, |_, _| {
        called = true;
        Ok(vec![])
    });
    assert_eq!(err.err().as_deref(), Some("manifest SHA-256 mismatch"));
    assert!(!called);

    let oversized = format!(
        "AXFETCH http://10.0.2.2:8080/kernel.bin {}",
        "a".repeat(MAX_LINE_BYTES)
    );
    assert_eq!(
        receive(&oversized, &digest, |_, _| Ok(vec![]))
            .err()
            .as_deref(),
        Some("control line exceeds maximum length")
    );

    let line = format!("AXFETCH http://10.0.2.2:8080/sess/kernel.bin {json}");
    let (store, boot_id) = receive(&line, &digest, |target, expected_len| {
        let data = match target.path() {
            "/sess/kernel.bin" => kernel.as_slice(),
            "/sess/target.dtb" => dtb.as_slice(),
            "/sess/initramfs.bin" => initramfs.as_slice(),
            _ => unreachable!(),
        };
        assert_eq!(expected_len, data.len());
        Ok(data.to_vec())
    })
    .unwrap();
    assert_eq!(boot_id, "pull");
    assert_eq!(store.status_for(&boot_id).unwrap().phase, "ready");
    assert_eq!(
        store.job(&boot_id).unwrap().kernel(),
        Some(kernel.as_slice())
    );
    assert_eq!(store.job(&boot_id).unwrap().dtb(), Some(dtb.as_slice()));
    assert_eq!(
        store.job(&boot_id).unwrap().initramfs(),
        Some(initramfs.as_slice())
    );
}

#[test]
fn sibling_url_replaces_only_trailing_kernel_bin() {
    let base = parse_http_ipv4_url("http://10.0.2.2:8080/session/kernel.bin").unwrap();
    assert_eq!(
        sibling_url(&base, DTB_FILE_NAME).unwrap(),
        FetchUrl {
            ip: base.ip(),
            port: base.port(),
            path: String::from("/session/target.dtb"),
        }
    );
    assert_eq!(
        sibling_url(&base, INITRAMFS_FILE_NAME).unwrap(),
        FetchUrl {
            ip: base.ip(),
            port: base.port(),
            path: String::from("/session/initramfs.bin"),
        }
    );

    let root = parse_http_ipv4_url("http://10.0.2.2:8080/kernel.bin").unwrap();
    assert_eq!(
        sibling_url(&root, DTB_FILE_NAME).unwrap().path(),
        "/target.dtb"
    );

    for bad in [
        "http://10.0.2.2:8080/session/mykernel.bin",
        "http://10.0.2.2:8080/session/kernel.bin.bak",
        "http://10.0.2.2:8080/session/kernel.bin/",
    ] {
        let url = parse_http_ipv4_url(bad).unwrap();
        assert!(sibling_url(&url, DTB_FILE_NAME).is_err());
    }
}

#[test]
fn fetch_plan_and_transactional_store_handle_extra_files() {
    let kernel = b"kern";
    let dtb = b"dtb";
    let initramfs = b"init";
    let url = parse_http_ipv4_url("http://10.0.2.2:8080/sess/kernel.bin").unwrap();
    let manifest = DeviceBootJob {
        boot_id: "pull".into(),
        kernel: desc(kernel),
        initramfs: Some(desc(initramfs)),
        dtb: Some(desc(dtb)),
        cmdline: None,
    };

    let mut store = BootJobStore::default();
    store
        .create(
            manifest.clone(),
            MAX_ARM64_KERNEL_BYTES,
            MAX_HTTP_BOOT_INITRAMFS_BYTES,
        )
        .unwrap();
    let plan = build_fetch_plan(&store, "pull", &url).unwrap();
    assert_eq!(plan.len(), 3);
    assert_eq!(plan[0].kind, FileKind::Kernel);
    assert_eq!(plan[1].kind, FileKind::Dtb);
    assert_eq!(plan[1].url.path(), "/sess/target.dtb");
    assert_eq!(plan[2].kind, FileKind::Initramfs);
    assert_eq!(plan[2].url.path(), "/sess/initramfs.bin");

    fetch_plan_into_store(&mut store, "pull", &plan, |target, _| {
        Ok(match target.path() {
            "/sess/kernel.bin" => kernel.to_vec(),
            "/sess/target.dtb" => dtb.to_vec(),
            "/sess/initramfs.bin" => initramfs.to_vec(),
            _ => unreachable!(),
        })
    })
    .unwrap();
    assert_eq!(store.status_for("pull").unwrap().phase, "ready");
    assert_eq!(store.job("pull").unwrap().dtb(), Some(dtb.as_slice()));

    let mut failed_store = BootJobStore::default();
    failed_store
        .create(
            manifest,
            MAX_ARM64_KERNEL_BYTES,
            MAX_HTTP_BOOT_INITRAMFS_BYTES,
        )
        .unwrap();
    let mut requested = vec![];
    let err = fetch_plan_into_store(&mut failed_store, "pull", &plan, |target, _| {
        requested.push(String::from(target.path()));
        if target.path() == "/sess/target.dtb" {
            return Err("HTTP content-length mismatch");
        }
        Ok(kernel.to_vec())
    });
    assert!(err.is_err());
    assert_eq!(requested, vec!["/sess/kernel.bin", "/sess/target.dtb"]);
    let status = failed_store.status_for("pull").unwrap();
    assert_eq!(status.phase, "failed");
    assert!(!status.dtb_received);
}

#[test]
fn response_head_checks_exact_length_and_rejects_ambiguous_headers() {
    assert!(parse_http_response_head(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n", 4).is_ok());
    assert!(parse_http_response_head(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n", 4).is_err());
    assert!(
        parse_http_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n",
            4
        )
        .is_err()
    );
    assert!(
        parse_http_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nLocation: /other\r\n\r\n",
            4
        )
        .is_err()
    );
}
