//! Host-side provisioning for AIC8800 vendor firmware.
//!
//! The build script only performs Cargo environment and cache orchestration;
//! candidate sources, verification and retry policy live here. The module is
//! compiled into the build script and into the host test target so the retry
//! contract is covered without exposing network dependencies to the bare-metal
//! library crate.

use std::{
    path::Path,
    time::{Duration, Instant},
};

/// Upstream firmware source: the repo referenced by the LicheeRV Nano
/// buildroot package `aic8800-sdio-firmware`, pinned to a fixed commit.
const FIRMWARE_REPO: &str = "lxowalle/aic8800-sdio-firmware";
const FIRMWARE_COMMIT: &str = "c56f910044cc854d6c553bcb9a644f3bca5a4c38";
const DOWNLOAD_ATTEMPTS: usize = 3;
const RETRY_DELAY: Duration = Duration::from_millis(250);
const PER_FILE_WAIT_BUDGET: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A pinned firmware blob and its integrity requirement.
pub(crate) struct FirmwareFile {
    /// File name under `OUT_DIR/firmware/` and the in-tree firmware dir.
    pub(crate) name: &'static str,
    /// Path within the upstream repo.
    pub(crate) remote_path: &'static str,
    /// Expected SHA-256 of the contents (lowercase hex).
    pub(crate) sha256: &'static str,
}

/// One candidate download location for a firmware blob.
pub(crate) struct DownloadSource {
    pub(crate) url: String,
    pub(crate) accept: Option<&'static str>,
}

/// Retry budget for one logical file.
#[derive(Clone, Copy)]
pub(crate) struct RetryPolicy {
    pub(crate) attempts: usize,
    pub(crate) retry_delay: Duration,
    pub(crate) total_wait_budget: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: DOWNLOAD_ATTEMPTS,
            retry_delay: RETRY_DELAY,
            total_wait_budget: PER_FILE_WAIT_BUDGET,
        }
    }
}

/// The exact set of blobs referenced by `src/firmware/mod.rs`.
pub(crate) const FIRMWARE_FILES: &[FirmwareFile] = &[
    FirmwareFile {
        name: "fmacfw_patch_8800dc_u02.bin",
        remote_path: "aic8800DC/fmacfw_patch_8800dc_u02.bin",
        sha256: "69d3ac2038da3b8e652ed1ec5079598ceb6df51db7b87b1d33f6d3c820c86a6f",
    },
    FirmwareFile {
        name: "fmacfw_patch_tbl_8800dc_u02.bin",
        remote_path: "aic8800DC/fmacfw_patch_tbl_8800dc_u02.bin",
        sha256: "62d53a223eda1ea064ba82a6fe67829d0720e9f4e87d26763fd13316ccd2a90b",
    },
    FirmwareFile {
        name: "fmacfw_patch_8800dc_h_u02.bin",
        remote_path: "aic8800DC/fmacfw_patch_8800dc_h_u02.bin",
        sha256: "f388dcb419a0f677c777a1eaad798156eabdfbb72c512a4d993df0dbc4f351d1",
    },
    FirmwareFile {
        name: "fmacfw_patch_tbl_8800dc_h_u02.bin",
        remote_path: "aic8800DC/fmacfw_patch_tbl_8800dc_h_u02.bin",
        sha256: "0469686691b72fa8296ff7abd1669ba978bdc0f115137fd392aa00a2717ff887",
    },
    FirmwareFile {
        name: "fmacfw_calib_8800dc_u02.bin",
        remote_path: "aic8800DC/fmacfw_calib_8800dc_u02.bin",
        sha256: "db3c90ba2336f71b87f2e2b92e71b6b395422e146e64e6863013d553baa90b48",
    },
    FirmwareFile {
        name: "fmacfw_calib_8800dc_h_u02.bin",
        remote_path: "aic8800DC/fmacfw_calib_8800dc_h_u02.bin",
        sha256: "12bdcdd48e41b33bfd74834bffa326b4469bea82e7134de079392fbc2508acc7",
    },
    FirmwareFile {
        name: "fmacfw_patch_8800dc_hbt_u02.bin",
        remote_path: "aic8800DC/fmacfw_patch_8800dc_hbt_u02.bin",
        sha256: "d8cd9f2d4e7f6dafc1d221dbb1174bf21b64ae29b23efc118fc565872d184317",
    },
    FirmwareFile {
        name: "fmacfw_patch_tbl_8800dc_hbt_u02.bin",
        remote_path: "aic8800DC/fmacfw_patch_tbl_8800dc_hbt_u02.bin",
        sha256: "0ac8a2d85c86e3d9cb04cf5a27178c1d5bd6b1b4396c8a72af16b19b3e08c8d6",
    },
    FirmwareFile {
        name: "fmacfw_calib_8800dc_hbt_u02.bin",
        remote_path: "aic8800DC/fmacfw_calib_8800dc_hbt_u02.bin",
        sha256: "11e4cbf3985e5cd924a48774fd8a2a7c2c3fd0bdddcff4500d1d00d534af54d0",
    },
    FirmwareFile {
        name: "fmacfw_8800d80_u02.bin",
        remote_path: "aic8800_and_aic8800D80/fmacfw_8800d80_u02.bin",
        sha256: "ffb49ede6004e58453f01489edf28b888b509529c3173554c98aa94fbb33507d",
    },
];

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Read `path` and return its bytes if they match `expected_sha256`.
pub(crate) fn read_if_matches(path: &Path, expected_sha256: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    (sha256_hex(&bytes) == expected_sha256).then_some(bytes)
}

/// Candidate download sources for one blob, in preference order.
///
/// The primary host is `raw.githubusercontent.com`; the jsDelivr CDN and the
/// GitHub contents API (raw media type) are independent fallbacks so an outage
/// or HTTP 503 on one source does not break host builds and doc scans (#3619).
pub(crate) fn download_sources(file: &FirmwareFile) -> Vec<DownloadSource> {
    if file.remote_path.is_empty() {
        return Vec::new();
    }
    vec![
        DownloadSource {
            url: format!(
                "https://raw.githubusercontent.com/{FIRMWARE_REPO}/{FIRMWARE_COMMIT}/{}",
                file.remote_path
            ),
            accept: None,
        },
        DownloadSource {
            url: format!(
                "https://cdn.jsdelivr.net/gh/{FIRMWARE_REPO}@{FIRMWARE_COMMIT}/{}",
                file.remote_path
            ),
            accept: None,
        },
        DownloadSource {
            url: format!(
                "https://api.github.com/repos/{FIRMWARE_REPO}/contents/{}?ref={FIRMWARE_COMMIT}",
                file.remote_path
            ),
            accept: Some("application/vnd.github.raw"),
        },
    ]
}

struct SourceFailure {
    retryable: bool,
    message: String,
}

fn is_retryable_status(code: u16) -> bool {
    matches!(code, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn classify_error(err: ureq::Error) -> SourceFailure {
    let retryable = match &err {
        ureq::Error::StatusCode(code) => is_retryable_status(*code),
        ureq::Error::BadUri(_) | ureq::Error::InvalidProxyUrl | ureq::Error::TooManyRedirects => {
            false
        }
        _ => true,
    };
    SourceFailure {
        retryable,
        message: err.to_string(),
    }
}

fn fetch_source(
    agent: &ureq::Agent,
    source: &DownloadSource,
    request_timeout: Duration,
) -> Result<Vec<u8>, SourceFailure> {
    let mut request = agent
        .get(&source.url)
        .config()
        .timeout_global(Some(request_timeout))
        .build();
    if let Some(accept) = source.accept {
        request = request.header("Accept", accept);
    }
    let mut response = request.call().map_err(classify_error)?;
    response
        .body_mut()
        .read_to_vec()
        .map_err(|err| SourceFailure {
            retryable: true,
            message: err.to_string(),
        })
}

/// Download `expected_sha256`'s bytes by trying every source in order.
///
/// Retryable transport/status failures are retried on the same source within
/// the per-file wait budget. A permanent error or a payload with the wrong
/// digest is rejected immediately and the next source is tried.
pub(crate) fn download_bytes(
    agent: &ureq::Agent,
    sources: &[DownloadSource],
    expected_sha256: &str,
    policy: RetryPolicy,
) -> Result<Vec<u8>, String> {
    if sources.is_empty() {
        return Err("no download sources configured".to_owned());
    }
    if policy.total_wait_budget.is_zero() {
        return Err("per-file wait budget is zero; no download requests issued".to_owned());
    }
    let file_deadline = Instant::now() + policy.total_wait_budget;
    let mut failures = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let remaining_sources = sources.len() - index;
        let now = Instant::now();
        let file_remaining = file_deadline.saturating_duration_since(now);
        if file_remaining.is_zero() {
            failures.push(format!(
                "per-file wait budget {:?} exhausted",
                policy.total_wait_budget
            ));
            break;
        }
        // Reserve a fair share of the remaining file budget for this source;
        // time saved by an earlier source is left to the later sources.
        let source_deadline = now + file_remaining / remaining_sources as u32;
        for attempt in 1..=policy.attempts {
            let now = Instant::now();
            if now >= file_deadline {
                failures.push(format!(
                    "per-file wait budget {:?} exhausted",
                    policy.total_wait_budget
                ));
                return Err(failures.join("; "));
            }
            if now >= source_deadline {
                break;
            }
            let source_remaining = source_deadline.saturating_duration_since(now);
            let request_timeout = source_remaining.min(REQUEST_TIMEOUT);
            if request_timeout.is_zero() {
                break;
            }
            match fetch_source(agent, source, request_timeout) {
                Ok(bytes) if sha256_hex(&bytes) == expected_sha256 => return Ok(bytes),
                Ok(bytes) => {
                    failures.push(format!(
                        "{} (attempt {attempt}/{}): sha256 mismatch, expected {expected_sha256}, \
                         got {}",
                        source.url,
                        policy.attempts,
                        sha256_hex(&bytes)
                    ));
                    break;
                }
                Err(failure) => {
                    failures.push(format!(
                        "{} (attempt {attempt}/{}): {}",
                        source.url, policy.attempts, failure.message
                    ));
                    if !failure.retryable {
                        break;
                    }
                    if attempt < policy.attempts {
                        let now = Instant::now();
                        let remaining = source_deadline.saturating_duration_since(now);
                        let backoff = policy.retry_delay * attempt as u32;
                        if remaining <= backoff {
                            // This source has no budget for another backoff;
                            // leave any remaining time to the following source.
                            break;
                        }
                        if now + backoff >= file_deadline {
                            failures.push(format!(
                                "per-file wait budget {:?} exhausted",
                                policy.total_wait_budget
                            ));
                            return Err(failures.join("; "));
                        }
                        std::thread::sleep(backoff);
                    }
                }
            }
        }
    }
    Err(failures.join("; "))
}

fn offline_error(file: &FirmwareFile, err: &str) -> String {
    format!(
        "failed to provision AIC8800 firmware `{}` (pinned \
         {FIRMWARE_REPO}@{FIRMWARE_COMMIT}).\nAll download sources failed:\n{err}\n\nFor offline \
         builds, place the verified file at `$AIC8800_FIRMWARE_DIR/{name}` or \
         `drivers/net/aic8800/firmware/{name}` with sha256 `{sha}`.",
        file.name,
        name = file.name,
        sha = file.sha256
    )
}

/// Download one blob and include offline-cache guidance in any error.
pub(crate) fn download_with_sources(
    agent: &ureq::Agent,
    file: &FirmwareFile,
    sources: &[DownloadSource],
    policy: RetryPolicy,
) -> Result<Vec<u8>, String> {
    download_bytes(agent, sources, file.sha256, policy).map_err(|err| offline_error(file, &err))
}

/// HTTP client configured for firmware provisioning.
pub(crate) struct Client {
    agent: ureq::Agent,
}

impl Client {
    pub(crate) fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .into();
        Self { agent }
    }

    pub(crate) fn download(&self, file: &FirmwareFile) -> Result<Vec<u8>, String> {
        download_with_sources(
            &self.agent,
            file,
            &download_sources(file),
            RetryPolicy::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread::{self, JoinHandle},
    };

    use super::*;

    struct LoopbackServer {
        url: String,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    #[derive(Clone, Copy)]
    struct TestReply {
        status: u16,
        body: &'static [u8],
        delay: Duration,
    }

    impl LoopbackServer {
        fn new(responses: Vec<(u16, &'static [u8])>) -> Self {
            Self::with_replies(
                responses
                    .into_iter()
                    .map(|(status, body)| TestReply {
                        status,
                        body,
                        delay: Duration::ZERO,
                    })
                    .collect(),
            )
        }

        fn new_delayed(responses: Vec<(u16, &'static [u8], Duration)>) -> Self {
            Self::with_replies(
                responses
                    .into_iter()
                    .map(|(status, body, delay)| TestReply {
                        status,
                        body,
                        delay,
                    })
                    .collect(),
            )
        }

        fn with_replies(responses: Vec<TestReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
            listener
                .set_nonblocking(true)
                .expect("make loopback server nonblocking");
            let address = listener.local_addr().expect("loopback server address");
            let requests = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_requests = Arc::clone(&requests);
            let thread_stop = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut index = 0usize;
                while !thread_stop.load(Ordering::Acquire) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut request = [0u8; 1024];
                            let _ = stream.read(&mut request);
                            let reply = responses
                                .get(index)
                                .copied()
                                .or_else(|| responses.last().copied())
                                .unwrap_or(TestReply {
                                    status: 503,
                                    body: b"",
                                    delay: Duration::ZERO,
                                });
                            index += 1;
                            thread_requests.fetch_add(1, Ordering::AcqRel);
                            let mut delay = reply.delay;
                            while !delay.is_zero() && !thread_stop.load(Ordering::Acquire) {
                                let step = delay.min(Duration::from_millis(5));
                                thread::sleep(step);
                                delay = delay.saturating_sub(step);
                            }
                            if thread_stop.load(Ordering::Acquire) {
                                break;
                            }
                            let reason = match reply.status {
                                200 => "OK",
                                404 => "Not Found",
                                503 => "Service Unavailable",
                                _ => "Error",
                            };
                            let response = format!(
                                "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: \
                                 close\r\n\r\n",
                                reply.status,
                                reply.body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.write_all(reply.body);
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => thread::sleep(Duration::from_millis(2)),
                    }
                }
            });
            Self {
                url: format!("http://{address}/firmware.bin"),
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn source(&self) -> DownloadSource {
            DownloadSource {
                url: self.url.clone(),
                accept: None,
            }
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::Acquire)
        }
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn test_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .into()
    }

    fn test_policy() -> RetryPolicy {
        RetryPolicy {
            attempts: DOWNLOAD_ATTEMPTS,
            retry_delay: Duration::from_millis(1),
            total_wait_budget: Duration::from_secs(5),
        }
    }

    #[test]
    fn candidate_sources_cover_primary_cdn_and_api() {
        let sources = download_sources(&FIRMWARE_FILES[0]);
        let urls: Vec<&str> = sources.iter().map(|source| source.url.as_str()).collect();
        assert_eq!(urls.len(), 3);
        assert!(
            urls[0]
                .starts_with("https://raw.githubusercontent.com/lxowalle/aic8800-sdio-firmware/")
        );
        assert!(urls[1].starts_with("https://cdn.jsdelivr.net/gh/lxowalle/aic8800-sdio-firmware@"));
        assert!(
            urls[2].starts_with(
                "https://api.github.com/repos/lxowalle/aic8800-sdio-firmware/contents/"
            )
        );
        assert_eq!(sources[0].accept, None);
        assert_eq!(sources[1].accept, None);
        assert_eq!(sources[2].accept, Some("application/vnd.github.raw"));
    }

    #[test]
    fn retries_primary_after_transient_503_and_never_touches_backup() {
        let primary = LoopbackServer::new(vec![
            (503, b"unavailable".as_slice()),
            (200, b"firmware-bytes".as_slice()),
        ]);
        let backup = LoopbackServer::new(vec![(200, b"unexpected".as_slice())]);
        let expected = sha256_hex(b"firmware-bytes");

        let bytes = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            test_policy(),
        )
        .expect("the retried primary source should provide the blob");

        assert_eq!(bytes, b"firmware-bytes");
        assert_eq!(primary.requests(), 2);
        assert_eq!(backup.requests(), 0);
    }

    #[test]
    fn switches_to_backup_after_three_transient_failures() {
        let primary = LoopbackServer::new(vec![(503, b"unavailable".as_slice())]);
        let backup = LoopbackServer::new(vec![(200, b"firmware-bytes".as_slice())]);
        let expected = sha256_hex(b"firmware-bytes");

        let bytes = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            test_policy(),
        )
        .expect("the backup source should provide the blob");

        assert_eq!(bytes, b"firmware-bytes");
        assert_eq!(primary.requests(), DOWNLOAD_ATTEMPTS);
        assert_eq!(backup.requests(), 1);
    }

    #[test]
    fn rejects_wrong_digest_and_switches_without_retrying_the_source() {
        let primary = LoopbackServer::new(vec![(200, b"corrupt-firmware".as_slice())]);
        let backup = LoopbackServer::new(vec![(200, b"valid-firmware".as_slice())]);
        let expected = sha256_hex(b"valid-firmware");

        let bytes = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            test_policy(),
        )
        .expect("the valid source should be used after a digest mismatch");

        assert_eq!(bytes, b"valid-firmware");
        assert_eq!(primary.requests(), 1);
        assert_eq!(backup.requests(), 1);
    }

    #[test]
    fn permanent_http_error_switches_source_without_retrying() {
        let primary = LoopbackServer::new(vec![(404, b"missing".as_slice())]);
        let backup = LoopbackServer::new(vec![(200, b"valid-firmware".as_slice())]);
        let expected = sha256_hex(b"valid-firmware");

        let bytes = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            test_policy(),
        )
        .expect("the backup source should be used after a permanent error");

        assert_eq!(bytes, b"valid-firmware");
        assert_eq!(primary.requests(), 1);
        assert_eq!(backup.requests(), 1);
    }

    #[test]
    fn zero_wait_budget_issues_no_requests() {
        let primary = LoopbackServer::new(vec![(503, b"unavailable".as_slice())]);
        let backup = LoopbackServer::new(vec![(200, b"firmware-bytes".as_slice())]);
        let expected = sha256_hex(b"firmware-bytes");
        let policy = RetryPolicy {
            attempts: DOWNLOAD_ATTEMPTS,
            retry_delay: Duration::from_millis(10),
            total_wait_budget: Duration::ZERO,
        };

        let err = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            policy,
        )
        .expect_err("a zero wait budget must issue no requests");

        assert!(err.contains("per-file wait budget"), "{err}");
        assert_eq!(primary.requests(), 0);
        assert_eq!(backup.requests(), 0);
    }

    #[test]
    fn delayed_primary_leaves_budget_for_backup() {
        let primary = LoopbackServer::new_delayed(vec![(
            200,
            b"firmware-bytes".as_slice(),
            Duration::from_secs(2),
        )]);
        let backup = LoopbackServer::new(vec![(200, b"firmware-bytes".as_slice())]);
        let expected = sha256_hex(b"firmware-bytes");
        let policy = RetryPolicy {
            attempts: DOWNLOAD_ATTEMPTS,
            retry_delay: Duration::from_millis(1),
            total_wait_budget: Duration::from_millis(600),
        };

        let bytes = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            policy,
        )
        .expect("the backup source must receive the leftover budget");

        assert_eq!(bytes, b"firmware-bytes");
        assert!(primary.requests() >= 1);
        assert_eq!(backup.requests(), 1);
    }

    #[test]
    fn backoff_larger_than_source_budget_skips_retry() {
        let primary = LoopbackServer::new(vec![(503, b"unavailable".as_slice())]);
        let backup = LoopbackServer::new(vec![(200, b"firmware-bytes".as_slice())]);
        let expected = sha256_hex(b"firmware-bytes");
        let policy = RetryPolicy {
            attempts: DOWNLOAD_ATTEMPTS,
            retry_delay: Duration::from_secs(1),
            total_wait_budget: Duration::from_millis(400),
        };

        let bytes = download_bytes(
            &test_agent(),
            &[primary.source(), backup.source()],
            &expected,
            policy,
        )
        .expect("the backup source should be tried when backoff does not fit");

        assert_eq!(bytes, b"firmware-bytes");
        assert_eq!(primary.requests(), 1);
        assert_eq!(backup.requests(), 1);
    }

    #[test]
    fn all_sources_failing_reports_offline_guidance_and_request_counts() {
        let primary = LoopbackServer::new(vec![(503, b"unavailable".as_slice())]);
        let backup = LoopbackServer::new(vec![(503, b"unavailable".as_slice())]);

        let err = download_with_sources(
            &test_agent(),
            &FIRMWARE_FILES[0],
            &[primary.source(), backup.source()],
            test_policy(),
        )
        .expect_err("all sources failing must return an error");

        assert!(err.contains("All download sources failed"), "{err}");
        assert!(err.contains("$AIC8800_FIRMWARE_DIR/"), "{err}");
        assert!(err.contains("drivers/net/aic8800/firmware/"), "{err}");
        assert!(err.contains(FIRMWARE_FILES[0].sha256), "{err}");
        assert_eq!(primary.requests(), DOWNLOAD_ATTEMPTS);
        assert_eq!(backup.requests(), DOWNLOAD_ATTEMPTS);
    }

    #[test]
    fn empty_remote_path_reports_offline_guidance_without_network() {
        let file = FirmwareFile {
            name: "vendored.bin",
            remote_path: "",
            sha256: "00",
        };

        let err = Client::new()
            .download(&file)
            .expect_err("an empty remote path must fail with guidance");

        assert!(err.contains("$AIC8800_FIRMWARE_DIR/vendored.bin"), "{err}");
        assert!(
            err.contains("drivers/net/aic8800/firmware/vendored.bin"),
            "{err}"
        );
    }

    #[test]
    fn cache_file_must_match_the_pinned_digest() {
        let path = std::env::temp_dir().join(format!(
            "aic8800-firmware-cache-test-{}.bin",
            std::process::id()
        ));
        let bytes = b"cached-firmware";
        std::fs::write(&path, bytes).expect("write temporary firmware cache file");
        let expected = sha256_hex(bytes);

        assert_eq!(
            read_if_matches(&path, &expected).as_deref(),
            Some(bytes.as_slice())
        );
        assert!(read_if_matches(&path, "not-the-digest").is_none());

        std::fs::remove_file(&path).expect("remove temporary firmware cache file");
    }
}
