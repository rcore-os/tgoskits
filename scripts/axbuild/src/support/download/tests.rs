use tempfile::tempdir;

use super::*;

#[tokio::test]
async fn path_lock_excludes_other_openers_and_recovers_abandoned_locks() {
    let workspace = tempdir().unwrap();
    let output = workspace.path().join("download");
    let path = lock_path(&output);
    fs::write(&path, "pid=4294967295\n").unwrap();
    let owner = tokio::time::timeout(Duration::from_secs(5), acquire_path_lock(&output))
        .await
        .expect("an abandoned lock must not block a new download")
        .unwrap();

    // Another namespace cannot rely on the recorded PID or clock.
    let waiter = fs::File::options()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    waiter
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    assert!(matches!(
        waiter.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(owner);
    // A concurrent fork can retain the descriptor briefly until exec. Exercise
    // the actual bounded acquisition path and check the original inode again.
    let next = tokio::time::timeout(Duration::from_secs(5), acquire_path_lock(&output))
        .await
        .expect("the next owner must make progress once the first owner exits")
        .unwrap();
    assert!(matches!(
        waiter.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(next);
}

#[tokio::test]
async fn download_file_resumes_partial_download() {
    let server = TestServer::start_with_range_support(b"abcdef".to_vec(), true).await;
    let workspace = tempdir().unwrap();
    let output_path = workspace.path().join("rootfs.img.tar.gz");
    let part_path = part_path(&output_path);
    fs::write(&part_path, b"abc").unwrap();

    let client = http_client().unwrap();
    download_file(&client, &server.url(), &output_path)
        .await
        .unwrap();

    assert_eq!(fs::read(&output_path).unwrap(), b"abcdef");
    assert_eq!(server.last_range_header().as_deref(), Some("bytes=3-"));
}

#[tokio::test]
async fn download_file_restarts_when_range_is_ignored() {
    let server = TestServer::start_with_range_support(b"abcdef".to_vec(), false).await;
    let workspace = tempdir().unwrap();
    let output_path = workspace.path().join("rootfs.img.tar.gz");
    let part_path = part_path(&output_path);
    fs::write(&part_path, b"abc").unwrap();

    let client = http_client().unwrap();
    download_file(&client, &server.url(), &output_path)
        .await
        .unwrap();

    assert_eq!(fs::read(&output_path).unwrap(), b"abcdef");
    assert_eq!(server.last_range_header().as_deref(), Some("bytes=3-"));
}

#[tokio::test]
async fn download_file_restarts_when_range_is_invalid() {
    let server = TestServer::start_with_invalid_range(b"abcdef".to_vec()).await;
    let workspace = tempdir().unwrap();
    let output_path = workspace.path().join("rootfs.img.tar.gz");
    let part_path = part_path(&output_path);
    fs::write(&part_path, b"abcdefghi").unwrap();

    let client = http_client().unwrap();
    download_file(&client, &server.url(), &output_path)
        .await
        .unwrap();

    assert_eq!(fs::read(&output_path).unwrap(), b"abcdef");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn downloads_retry_transient_http_status() {
    for as_text in [false, true] {
        let server = TestServer::start_with_failures(
            b"abcdef".to_vec(),
            vec![StatusCode::TOO_MANY_REQUESTS, StatusCode::GATEWAY_TIMEOUT],
        )
        .await;
        let workspace = tempdir().unwrap();
        let output_path = workspace.path().join("rootfs.img.tar.gz");
        let client = http_client().unwrap();
        let body = if as_text {
            fetch_text(&client, &server.url()).await.unwrap()
        } else {
            download_file(&client, &server.url(), &output_path)
                .await
                .unwrap();
            fs::read_to_string(&output_path).unwrap()
        };
        assert_eq!(body, "abcdef");
        assert_eq!(server.request_count(), 3);
    }
}

#[tokio::test]
async fn downloads_stop_on_permanent_errors_or_exhausted_attempts() {
    for as_text in [false, true] {
        for (status, attempts) in [
            (StatusCode::NOT_FOUND, 1),
            (StatusCode::SERVICE_UNAVAILABLE, 5),
        ] {
            let server = TestServer::start_with_failures(b"abcdef".to_vec(), vec![status; 5]).await;
            let workspace = tempdir().unwrap();
            let output_path = workspace.path().join("rootfs.img.tar.gz");
            let client = http_client().unwrap();
            let result = if as_text {
                fetch_text(&client, &server.url()).await.map(|_| ())
            } else {
                download_file(&client, &server.url(), &output_path).await
            };
            let error = result.unwrap_err();
            assert!(error.to_string().contains(&format!("HTTP {status}")));
            assert_eq!(server.request_count(), attempts);
        }
    }
}

#[tokio::test]
async fn verified_download_rejects_archive_when_registry_digest_mismatches() {
    let server = TestServer::start_with_range_support(b"replacement".to_vec(), false).await;
    let workspace = tempdir().unwrap();
    let output_path = workspace.path().join("rootfs.img.tar.gz");
    fs::write(&output_path, b"untrusted-local-archive").unwrap();

    let client = http_client().unwrap();
    let err = download_file_verified_sha256(
        &client,
        &server.url(),
        &output_path,
        "0000000000000000000000000000000000000000000000000000000000000000",
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(err.contains("downloaded file checksum mismatch"));
    assert!(err.contains("95713e9cbdd1dfcb2d4080c2537f418d43ca0da25f0d7d6631f4f7c97b89dc47"));
    assert_eq!(server.request_count(), 1);
    assert!(!output_path.exists());
}

struct TestServer {
    handle: test_support::MockHandle,
}

impl TestServer {
    async fn start_with_failures(body: Vec<u8>, statuses: Vec<StatusCode>) -> Self {
        Self {
            handle: test_support::register_download_with_failures(
                "rootfs.img.tar.gz",
                body,
                test_support::MockRangeMode::Ignore,
                statuses,
            ),
        }
    }

    async fn start_with_invalid_range(body: Vec<u8>) -> Self {
        Self::start_inner(body, RangeMode::RejectInvalid).await
    }

    async fn start_with_range_support(body: Vec<u8>, support_range: bool) -> Self {
        let mode = if support_range {
            RangeMode::Support
        } else {
            RangeMode::Ignore
        };
        Self::start_inner(body, mode).await
    }

    async fn start_inner(body: Vec<u8>, range_mode: RangeMode) -> Self {
        let range_mode = match range_mode {
            RangeMode::Ignore => test_support::MockRangeMode::Ignore,
            RangeMode::Support => test_support::MockRangeMode::Support,
            RangeMode::RejectInvalid => test_support::MockRangeMode::RejectInvalid,
        };
        Self {
            handle: test_support::register_download("rootfs.img.tar.gz", body, range_mode),
        }
    }

    fn url(&self) -> String {
        self.handle.url().to_string()
    }

    fn request_count(&self) -> usize {
        self.handle.request_count()
    }

    fn last_range_header(&self) -> Option<String> {
        self.handle.last_range_header()
    }
}

#[derive(Clone, Copy)]
enum RangeMode {
    Ignore,
    Support,
    RejectInvalid,
}
