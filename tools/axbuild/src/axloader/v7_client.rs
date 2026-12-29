//! Device HTTP v7 client reusing `httpboot-protocol` contracts.

use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use httpboot_protocol::{
    DEVICE_PROTOCOL_VERSION_HEADER, DeviceBootImage, DeviceBootJob, DeviceBootStatus,
    LoaderDeviceStatus, SerialBinding, SerialBindingMode, UNSUPPORTED_PROTOCOL_CODE,
    decode_device_operation_error, device_protocol_version_header_value, valid_serial_id,
    validate_device_protocol_version,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use sha2::{Digest, Sha256};

const MAX_RESPONSE_BYTES: usize = 8 * 1024;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const STALE_BOOT_EPOCH: &str = "stale-boot-epoch";
const START_ACCEPTED_PHASE: &str = "ready_to_handoff";

/// Fixed boot ID used by `boot/axloader` when `qemu-fail-202-write` is enabled.
pub(crate) const QEMU_202_WRITE_FAILURE_BOOT_ID: &str = "qemu-202-write-failure";

/// v7 HTTP client bound to a single axloader base URL (e.g. `http://10.0.2.15:2999`).
pub(crate) struct V7Client {
    http: Client,
    base_url: String,
}

impl V7Client {
    pub(crate) fn new(base_url: impl Into<String>) -> anyhow::Result<Self> {
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(300))
            .build()
            .context("failed to initialize HTTP v7 client")?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        })
    }

    pub(crate) async fn wait_ready(
        &self,
        expected_arch: &str,
        timeout: Duration,
    ) -> anyhow::Result<LoaderDeviceStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let last_error = match self.get_status(Duration::from_secs(3)).await {
                Ok(status) if status.arch == expected_arch => return Ok(status),
                Ok(status) => format!(
                    "unexpected loader arch `{}` (expected `{expected_arch}`)",
                    status.arch
                ),
                Err(error) => format!("{error:#}"),
            };
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for axloader v7 status at {}: {last_error}",
                    self.base_url
                );
            }
            tokio::time::sleep(DEFAULT_POLL_INTERVAL).await;
        }
    }

    pub(crate) async fn get_status(&self, timeout: Duration) -> anyhow::Result<LoaderDeviceStatus> {
        let response = self
            .http
            .get(format!("{}/api/v1/status", self.base_url))
            .timeout(timeout)
            .send()
            .await?;
        let bytes = expect_status(response, &[StatusCode::OK]).await?;
        let parsed: LoaderDeviceStatus = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid loader status JSON from {}", self.base_url))?;
        validate_device_protocol_version(parsed.protocol_version)
            .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;
        Ok(parsed)
    }

    /// Run negative v7 checks (protocol gate, stale epoch, digest mismatch, unbound/wrong ID).
    pub(crate) async fn verify_negative_flows(
        &self,
        epoch: &str,
        serial_id: &str,
        binding_id: &str,
    ) -> anyhow::Result<()> {
        let protocol_resp = self
            .http
            .post(format!("{}/api/v1/boot/jobs", self.base_url))
            .header(DEVICE_PROTOCOL_VERSION_HEADER, "6")
            .header("X-Boot-Epoch", epoch)
            .body("{not-json")
            .send()
            .await?;
        expect_error_code(
            protocol_resp,
            StatusCode::BAD_REQUEST,
            UNSUPPORTED_PROTOCOL_CODE,
        )
        .await?;

        let bad_id = "axloader-negative-check";
        let bad_image = b"\x07invalid-aarch64-image";
        let bad_hash = sha256_hex(bad_image);
        let bad_job = DeviceBootJob {
            boot_id: bad_id.to_owned(),
            kernel: DeviceBootImage {
                size: bad_image.len() as u64,
                sha256: bad_hash.clone(),
            },
            initramfs: None,
            cmdline: None,
        };
        let stale_create = self
            .device_post("/api/v1/boot/jobs", STALE_BOOT_EPOCH)
            .json(&bad_job)
            .send()
            .await?;
        expect_error_code(stale_create, StatusCode::CONFLICT, "boot_epoch_mismatch").await?;
        let absent = self
            .http
            .get(format!("{}/api/v1/boot/jobs/{bad_id}", self.base_url))
            .send()
            .await?;
        expect_error_code(absent, StatusCode::NOT_FOUND, "unknown_boot_job").await?;

        self.verify_body_digest_mismatch(epoch).await?;

        self.create_job(
            epoch,
            bad_id,
            bad_image.len() as u64,
            &bad_hash,
            None,
            &[StatusCode::CREATED],
        )
        .await?;
        let upload = self
            .put_kernel(epoch, bad_id, &bad_hash, bad_image.to_vec())
            .await?;
        expect_status(upload, &[StatusCode::OK]).await?;

        let unbound = self.start_request(epoch, None, bad_id).send().await?;
        expect_error_code(unbound, StatusCode::CONFLICT, "serial_binding_required").await?;

        self.reject_wrong_serial_id(epoch, serial_id, binding_id)
            .await?;

        self.grant_bound_serial(epoch, serial_id, binding_id)
            .await?;

        let bad_start = self
            .start_request(epoch, Some(binding_id), bad_id)
            .send()
            .await?;
        expect_error_code(
            bad_start,
            StatusCode::UNPROCESSABLE_ENTITY,
            "image_load_failed",
        )
        .await?;
        self.expect_job_failed(bad_id, "image_load_failed").await?;
        self.cancel_job(epoch, bad_id).await
    }

    /// Grant bound serial binding, create job, upload kernel, check phase progression, and start.
    pub(crate) async fn upload_and_start(
        &self,
        epoch: &str,
        serial_id: &str,
        binding_id: &str,
        boot_id: &str,
        kernel: Vec<u8>,
        cmdline: &str,
    ) -> anyhow::Result<()> {
        let uploaded_bytes = self
            .stage_for_start(epoch, serial_id, binding_id, boot_id, kernel, cmdline)
            .await?;
        self.start_and_verify(epoch, binding_id, boot_id, uploaded_bytes)
            .await
    }

    /// Create job, upload kernel, verify `ready` state, and grant bound serial binding.
    pub(crate) async fn stage_for_start(
        &self,
        epoch: &str,
        serial_id: &str,
        binding_id: &str,
        boot_id: &str,
        kernel: Vec<u8>,
        cmdline: &str,
    ) -> anyhow::Result<usize> {
        let kernel_bytes = kernel.len();
        let digest = sha256_hex(&kernel);
        self.create_job(
            epoch,
            boot_id,
            kernel_bytes as u64,
            &digest,
            Some(cmdline),
            &[StatusCode::CREATED, StatusCode::OK],
        )
        .await?;

        let after_create = self.get_job(boot_id).await?;
        ensure!(
            after_create.phase != "failed"
                && !after_create.kernel_received
                && after_create.last_error.is_none(),
            "unexpected initial job state: {after_create:?}"
        );

        let upload = self.put_kernel(epoch, boot_id, &digest, kernel).await?;
        expect_status(upload, &[StatusCode::OK]).await?;

        let after_upload = self.get_job(boot_id).await?;
        ensure!(
            after_upload.phase == "ready"
                && after_upload.kernel_received
                && after_upload.last_error.is_none(),
            "expected ready phase after kernel upload, got {after_upload:?}"
        );

        self.grant_bound_serial(epoch, serial_id, binding_id)
            .await?;
        Ok(kernel_bytes)
    }

    /// Issue a start request expected to fail its 202 response write without sending a reply.
    pub(crate) async fn start_expect_write_failure(
        &self,
        epoch: &str,
        binding_id: &str,
        boot_id: &str,
    ) -> anyhow::Result<()> {
        match self
            .start_request(epoch, Some(binding_id), boot_id)
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status();
                let body = read_bounded_body(response)
                    .await
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b.bytes).into_owned())
                    .unwrap_or_else(|| "<unreadable>".to_owned());
                bail!(
                    "expected injected 202 write failure without HTTP response, got HTTP {status} \
                     body={body}"
                );
            }
            Err(error) => {
                ensure!(
                    !error.is_timeout() && !error.is_connect(),
                    "first start failed before reaching 202 write-failure path: {error:#}"
                );
            }
        }
        Ok(())
    }

    /// Start a staged job, verify the complete 202 JSON handoff phase, and log uploaded bytes.
    pub(crate) async fn start_and_verify(
        &self,
        epoch: &str,
        binding_id: &str,
        boot_id: &str,
        uploaded_bytes: usize,
    ) -> anyhow::Result<()> {
        let start = self
            .start_request(epoch, Some(binding_id), boot_id)
            .send()
            .await?;
        let bytes = expect_status(start, &[StatusCode::ACCEPTED]).await?;
        parse_start_accepted(&bytes)?;
        println!(
            "axloader v7: boot_id={boot_id} uploaded_bytes={uploaded_bytes} \
             start_phase={START_ACCEPTED_PHASE}"
        );
        Ok(())
    }

    pub(crate) async fn grant_bound_serial(
        &self,
        epoch: &str,
        serial_id: &str,
        binding_id: &str,
    ) -> anyhow::Result<()> {
        ensure!(
            valid_serial_id(serial_id),
            "serial_id must be 32 lowercase hexadecimal characters, got `{serial_id}`"
        );
        ensure!(
            valid_serial_id(binding_id),
            "binding_id must be 32 lowercase hexadecimal characters, got `{binding_id}`"
        );
        let binding = SerialBinding {
            serial_id: serial_id.to_owned(),
            binding_id: binding_id.to_owned(),
            mode: SerialBindingMode::Bound,
        };
        let response = self
            .device_post("/api/v1/serial/continue", epoch)
            .json(&binding)
            .send()
            .await?;
        expect_status(response, &[StatusCode::OK]).await?;
        self.verify_bound_status(epoch, serial_id, binding_id).await
    }

    pub(crate) async fn verify_bound_status(
        &self,
        epoch: &str,
        serial_id: &str,
        binding_id: &str,
    ) -> anyhow::Result<()> {
        let status = self.get_status(Duration::from_secs(3)).await?;
        check_bound_status(&status, epoch, serial_id, binding_id)
    }

    async fn reject_wrong_serial_id(
        &self,
        epoch: &str,
        serial_id: &str,
        binding_id: &str,
    ) -> anyhow::Result<()> {
        let wrong_id = super::serial::mismatched_serial_id(serial_id);
        let binding = SerialBinding {
            serial_id: wrong_id,
            binding_id: binding_id.to_owned(),
            mode: SerialBindingMode::Bound,
        };
        let response = self
            .device_post("/api/v1/serial/continue", epoch)
            .json(&binding)
            .send()
            .await?;
        expect_error_code(response, StatusCode::CONFLICT, "serial_binding_conflict").await?;
        self.verify_unbound_status(epoch, serial_id).await
    }

    pub(crate) async fn verify_unbound_status(
        &self,
        epoch: &str,
        serial_id: &str,
    ) -> anyhow::Result<()> {
        let status = self.get_status(Duration::from_secs(3)).await?;
        check_unbound_status(&status, epoch, serial_id)
    }

    pub(crate) async fn get_job(&self, boot_id: &str) -> anyhow::Result<DeviceBootStatus> {
        let response = self
            .http
            .get(format!("{}/api/v1/boot/jobs/{boot_id}", self.base_url))
            .send()
            .await?;
        let bytes = expect_status(response, &[StatusCode::OK]).await?;
        serde_json::from_slice(&bytes).context("invalid boot job status JSON")
    }

    async fn verify_body_digest_mismatch(&self, epoch: &str) -> anyhow::Result<()> {
        let digest_id = "axloader-digest-check";
        let expected = b"axloader-digest-payload";
        let expected_hash = sha256_hex(expected);
        let mut wrong_body = expected.to_vec();
        wrong_body[0] ^= 0xff;

        self.create_job(
            epoch,
            digest_id,
            expected.len() as u64,
            &expected_hash,
            None,
            &[StatusCode::CREATED],
        )
        .await?;
        let bad_upload = self
            .put_kernel(epoch, digest_id, &expected_hash, wrong_body)
            .await?;
        expect_error_code(
            bad_upload,
            StatusCode::UNPROCESSABLE_ENTITY,
            "image_digest_mismatch",
        )
        .await?;
        self.expect_job_failed(digest_id, "image_digest_mismatch")
            .await?;

        let stale_put = self
            .put_kernel(STALE_BOOT_EPOCH, digest_id, &expected_hash, vec![0])
            .await?;
        expect_error_code(stale_put, StatusCode::CONFLICT, "boot_epoch_mismatch").await?;
        let replay_put = self
            .put_kernel(epoch, digest_id, &expected_hash, vec![0])
            .await?;
        expect_error_code(
            replay_put,
            StatusCode::UNPROCESSABLE_ENTITY,
            "image_digest_mismatch",
        )
        .await?;
        self.expect_job_failed(digest_id, "image_digest_mismatch")
            .await?;
        self.cancel_job(epoch, digest_id).await
    }

    async fn create_job(
        &self,
        epoch: &str,
        boot_id: &str,
        size: u64,
        sha256: &str,
        cmdline: Option<&str>,
        expected: &[StatusCode],
    ) -> anyhow::Result<()> {
        let job = DeviceBootJob {
            boot_id: boot_id.to_owned(),
            kernel: DeviceBootImage {
                size,
                sha256: sha256.to_owned(),
            },
            initramfs: None,
            cmdline: cmdline.map(str::to_owned),
        };
        let response = self
            .device_post("/api/v1/boot/jobs", epoch)
            .json(&job)
            .send()
            .await?;
        expect_status(response, expected).await?;
        Ok(())
    }

    async fn put_kernel(
        &self,
        epoch: &str,
        boot_id: &str,
        digest_header: &str,
        body: Vec<u8>,
    ) -> anyhow::Result<Response> {
        let len = body.len();
        self.device_put(&format!("/api/v1/boot/jobs/{boot_id}/kernel"), epoch)
            .header("X-Image-Sha256", digest_header)
            .header("Content-Length", len)
            .body(body)
            .send()
            .await
            .context("failed to send kernel upload request")
    }

    async fn cancel_job(&self, epoch: &str, boot_id: &str) -> anyhow::Result<()> {
        let response = self
            .http
            .delete(format!("{}/api/v1/boot/jobs/{boot_id}", self.base_url))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .send()
            .await?;
        let body = expect_status(response, &[StatusCode::NO_CONTENT]).await?;
        ensure!(body.is_empty(), "expected empty 204 body for job cancel");
        Ok(())
    }

    async fn expect_job_failed(&self, boot_id: &str, expected_code: &str) -> anyhow::Result<()> {
        let failed = self.get_job(boot_id).await?;
        ensure!(
            failed.phase == "failed" && !failed.kernel_received,
            "expected failed phase without kernel_received for `{boot_id}`, got {failed:?}"
        );
        let code = failed.last_error.as_ref().map(|err| err.code.as_str());
        ensure!(
            code == Some(expected_code),
            "expected terminal error `{expected_code}` for `{boot_id}`, got {code:?}"
        );
        Ok(())
    }

    fn start_request(
        &self,
        epoch: &str,
        binding_id: Option<&str>,
        boot_id: &str,
    ) -> RequestBuilder {
        let req = self.device_post(&format!("/api/v1/boot/jobs/{boot_id}/start"), epoch);
        match binding_id {
            Some(id) => req.header("X-Serial-Binding", id),
            None => req,
        }
    }

    fn device_post(&self, path: &str, epoch: &str) -> RequestBuilder {
        self.http
            .post(format!("{}{path}", self.base_url))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
    }

    fn device_put(&self, path: &str, epoch: &str) -> RequestBuilder {
        self.http
            .put(format!("{}{path}", self.base_url))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

struct BoundedBody {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn read_bounded_body(mut response: Response) -> anyhow::Result<BoundedBody> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await? {
        let remaining = MAX_RESPONSE_BYTES.saturating_sub(bytes.len());
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(BoundedBody { bytes, truncated })
}

async fn expect_status(response: Response, expected: &[StatusCode]) -> anyhow::Result<Vec<u8>> {
    let status = response.status();
    if !expected.contains(&status) {
        bail!("{}", decode_failure(response).await);
    }
    let body = read_bounded_body(response)
        .await
        .with_context(|| format!("failed to read complete device HTTP {status} response body"))?;
    ensure!(
        !body.truncated,
        "device HTTP {status} response body exceeded {MAX_RESPONSE_BYTES} bytes"
    );
    Ok(body.bytes)
}

async fn expect_error_code(
    response: Response,
    expected_status: StatusCode,
    expected_code: &str,
) -> anyhow::Result<()> {
    let bytes = expect_status(response, &[expected_status]).await?;
    let err = decode_device_operation_error(&bytes).map_err(|_| {
        anyhow::anyhow!(
            "invalid error JSON for HTTP {expected_status} (expected `{expected_code}`): {}",
            String::from_utf8_lossy(&bytes)
        )
    })?;
    ensure!(
        err.code == expected_code,
        "expected error code `{expected_code}`, got `{}`: {}",
        err.code,
        err.message
    );
    Ok(())
}

fn parse_start_accepted(bytes: &[u8]) -> anyhow::Result<()> {
    let payload: serde_json::Value = serde_json::from_slice(bytes).with_context(|| {
        format!(
            "invalid 202 start response JSON: {}",
            String::from_utf8_lossy(bytes)
        )
    })?;
    let phase = payload.get("phase").and_then(serde_json::Value::as_str);
    ensure!(
        phase == Some(START_ACCEPTED_PHASE),
        "expected 202 start phase `{START_ACCEPTED_PHASE}`, got {payload}"
    );
    Ok(())
}

async fn decode_failure(response: Response) -> String {
    let status = response.status();
    match read_bounded_body(response).await {
        Ok(body) if !body.truncated => match decode_device_operation_error(&body.bytes) {
            Ok(err) if !err.code.is_empty() && !err.message.is_empty() => {
                format!("device HTTP {status}: {}: {}", err.code, err.message)
            }
            _ => format!(
                "device HTTP {status}: {}",
                String::from_utf8_lossy(&body.bytes)
            ),
        },
        Ok(body) => format!(
            "device HTTP {status}: response truncated: {}",
            String::from_utf8_lossy(&body.bytes)
        ),
        Err(error) => format!("device HTTP {status}: failed to read response body: {error:#}"),
    }
}

fn check_bound_status(
    status: &LoaderDeviceStatus,
    epoch: &str,
    serial_id: &str,
    binding_id: &str,
) -> anyhow::Result<()> {
    ensure!(
        status.boot_epoch.eq_ignore_ascii_case(epoch),
        "loader boot_epoch `{}` changed during bound verification (expected `{epoch}`)",
        status.boot_epoch
    );
    let serial = super::serial::require_ready_serial(status)?;
    ensure!(
        serial.serial_id == serial_id,
        "loader serial_id `{}` changed during bound verification (expected `{serial_id}`)",
        serial.serial_id
    );
    let expected = SerialBinding {
        serial_id: serial_id.to_owned(),
        binding_id: binding_id.to_owned(),
        mode: SerialBindingMode::Bound,
    };
    ensure!(
        serial.binding.as_ref() == Some(&expected),
        "expected confirmed bound serial state {:?}, got {:?}",
        expected,
        serial.binding
    );
    Ok(())
}

fn check_unbound_status(
    status: &LoaderDeviceStatus,
    epoch: &str,
    serial_id: &str,
) -> anyhow::Result<()> {
    ensure!(
        status.boot_epoch.eq_ignore_ascii_case(epoch),
        "loader boot_epoch `{}` changed during negative serial check (expected `{epoch}`)",
        status.boot_epoch
    );
    let serial = super::serial::require_ready_serial(status)?;
    ensure!(
        serial.serial_id == serial_id,
        "loader serial_id `{}` changed during negative serial check (expected `{serial_id}`)",
        serial.serial_id
    );
    ensure!(
        serial.binding.is_none(),
        "rejected wrong serial_id unexpectedly mutated serial binding: {:?}",
        serial.binding
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use httpboot_protocol::{LoaderHardwareInfo, LoaderSerialStatus, MacAddress};

    use super::*;

    fn sample_status(
        epoch: &str,
        serial_id: &str,
        binding: Option<SerialBinding>,
    ) -> LoaderDeviceStatus {
        LoaderDeviceStatus {
            protocol_version: 7,
            boot_epoch: epoch.to_owned(),
            mac_address: MacAddress::new([2, 0, 0, 0, 0, 1]),
            current_mac_address: MacAddress::new([2, 0, 0, 0, 0, 1]),
            arch: "aarch64".to_owned(),
            loader_version: "0.1.0".to_owned(),
            hardware: LoaderHardwareInfo::default(),
            boot: None,
            ota: None,
            serial: Some(LoaderSerialStatus {
                serial_id: serial_id.to_owned(),
                ready: true,
                parameters: None,
                binding,
                error: None,
            }),
        }
    }

    #[test]
    fn parse_start_accepted_requires_ready_to_handoff_phase() {
        parse_start_accepted(br#"{"phase":"ready_to_handoff"}"#).unwrap();
        assert!(parse_start_accepted(b"").is_err());
        assert!(parse_start_accepted(b"{}").is_err());
        assert!(parse_start_accepted(br#"{"phase":"ready"}"#).is_err());
        assert!(parse_start_accepted(br#"{"phase":123}"#).is_err());
    }

    #[test]
    fn check_bound_status_rejects_direct_mode_and_id_mismatch() {
        let epoch = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let serial_id = "0123456789abcdef0123456789abcdef";
        let binding_id = "fedcba9876543210fedcba9876543210";
        let bound = SerialBinding {
            serial_id: serial_id.to_owned(),
            binding_id: binding_id.to_owned(),
            mode: SerialBindingMode::Bound,
        };
        let direct = SerialBinding {
            mode: SerialBindingMode::Direct,
            ..bound.clone()
        };

        check_bound_status(
            &sample_status(epoch, serial_id, Some(bound)),
            epoch,
            serial_id,
            binding_id,
        )
        .unwrap();
        assert!(
            check_bound_status(
                &sample_status(epoch, serial_id, Some(direct)),
                epoch,
                serial_id,
                binding_id,
            )
            .is_err()
        );
        assert!(
            check_bound_status(
                &sample_status(epoch, epoch, None),
                epoch,
                serial_id,
                binding_id,
            )
            .is_err()
        );
        check_unbound_status(&sample_status(epoch, serial_id, None), epoch, serial_id).unwrap();
        assert!(
            check_unbound_status(
                &sample_status(
                    epoch,
                    serial_id,
                    Some(SerialBinding {
                        serial_id: serial_id.to_owned(),
                        binding_id: binding_id.to_owned(),
                        mode: SerialBindingMode::Bound,
                    }),
                ),
                epoch,
                serial_id,
            )
            .is_err()
        );
    }
}
