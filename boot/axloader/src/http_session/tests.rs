use alloc::{collections::VecDeque, format, rc::Rc, string::String, vec, vec::Vec};
use core::cell::Cell;

use httpboot_protocol::{
    BootCapabilities, DEVICE_PROTOCOL_VERSION, DEVICE_PROTOCOL_VERSION_HEADER, DeviceBootImage,
    DeviceBootJob, DeviceBootStatus, DeviceOperationError, LoaderDeviceStatus, LoaderHardwareInfo,
    LoaderOtaState, LoaderSerialStatus, MacAddress, OtaSource, SerialBinding, SerialBindingMode,
    SerialFrameDecoder, SerialParameters, SerialProtocolError,
};
use sha2::{Digest, Sha256};

use super::{
    BodyReadError, BodySource, BootBackend, BootController, ControllerConfig, OtaBackend,
    OtaUploadError, OtaUploadRequest, RequestIo, SERIAL_BEACON_FRAME_LEN, SessionAction,
    beacon_serial_id, format_serial_beacon_frame, handle_request, hex_encode, is_serial_bound,
    parse_axloader_seed, read_exact_body, wire::IoBodySource,
};
use crate::{
    boot_job::{BootJob, FileKind, operation_error},
    http_control::MAX_IMAGE_BYTES,
};

struct FnBodySource<'a>(&'a mut dyn FnMut(&mut [u8]) -> Result<usize, BodyReadError>);

impl BodySource for FnBodySource<'_> {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, BodyReadError> {
        (self.0)(buf)
    }
}

const TEST_EPOCH: &str = "0123456789abcdef0123456789abcdef";
const TEST_BINDING: &str = "fedcba9876543210fedcba9876543210";

struct MockExecution {
    cancelled: Rc<Cell<usize>>,
    dropped: Rc<Cell<usize>>,
}

impl Drop for MockExecution {
    fn drop(&mut self) {
        self.dropped.set(self.dropped.get() + 1);
    }
}

struct MockBoot {
    fail_prepare: Option<DeviceOperationError>,
    last_dtb: Option<Vec<u8>>,
    stream_dtb: bool,
    cancelled: Rc<Cell<usize>>,
    dropped: Rc<Cell<usize>>,
}

impl Default for MockBoot {
    fn default() -> Self {
        Self {
            fail_prepare: None,
            last_dtb: None,
            stream_dtb: false,
            cancelled: Rc::new(Cell::new(0)),
            dropped: Rc::new(Cell::new(0)),
        }
    }
}

impl BootBackend for MockBoot {
    type Execution = MockExecution;

    fn receive_dtb(
        &mut self,
        image: &DeviceBootImage,
        read: &mut dyn FnMut(&mut [u8]) -> Result<(), BodyReadError>,
    ) -> Option<Result<(), DeviceOperationError>> {
        self.stream_dtb.then(|| {
            // Firmware can only report its own status across this boundary.
            read(&mut vec![0; image.size as usize])
                .map_err(|_| operation_error("dtb_prepare_failed", "firmware read failed"))
        })
    }

    fn prepare(&mut self, job: &BootJob) -> Result<Self::Execution, DeviceOperationError> {
        if let Some(error) = self.fail_prepare.take() {
            return Err(error);
        }
        self.last_dtb = job.dtb().map(<[u8]>::to_vec);
        Ok(MockExecution {
            cancelled: self.cancelled.clone(),
            dropped: self.dropped.clone(),
        })
    }

    fn cancel_execution(execution: Self::Execution) {
        execution.cancelled.set(execution.cancelled.get() + 1);
        drop(execution);
    }
}

struct MockOta {
    trial: bool,
    uploaded: Vec<u8>,
    confirmed: bool,
    update_id: [u8; 36],
}

impl Default for MockOta {
    fn default() -> Self {
        Self {
            trial: false,
            uploaded: Vec::new(),
            confirmed: false,
            update_id: *b"01234567-89ab-cdef-0123-456789abcdef",
        }
    }
}

impl OtaBackend for MockOta {
    fn trial(&self) -> bool {
        self.trial
    }

    fn protocol_state(&self) -> LoaderOtaState {
        LoaderOtaState {
            active_sha256: "aa".repeat(32),
            running_sha256: "aa".repeat(32),
            pending_update_id: self
                .trial
                .then(|| String::from("01234567-89ab-cdef-0123-456789abcdef")),
            trial: self.trial,
            source: self.trial.then_some(OtaSource::Server),
            last_update_id: None,
            last_outcome: None,
        }
    }

    fn status_json(&self) -> serde_json::Value {
        serde_json::json!({ "trial": self.trial, "confirmed": self.confirmed })
    }

    fn confirm(&mut self, update_id: &str, source: OtaSource) -> Result<(), DeviceOperationError> {
        if !self.trial
            || source != OtaSource::Server
            || update_id.as_bytes() != self.update_id.as_slice()
        {
            return Err(operation_error("ota_confirmation_conflict", "mismatch"));
        }
        self.trial = false;
        self.confirmed = true;
        Ok(())
    }

    fn next_direct_id(&self, _digest: &[u8; 32]) -> [u8; 36] {
        self.update_id
    }

    fn upload_image(
        &mut self,
        request: &OtaUploadRequest,
        initial: &[u8],
        read_chunk: &mut dyn FnMut(&mut [u8]) -> Result<usize, BodyReadError>,
    ) -> Result<(), OtaUploadError> {
        let mut source = FnBodySource(read_chunk);
        let body = read_exact_body(request.length, initial, None, &mut source)
            .map_err(|_| OtaUploadError::Io("mock read failed"))?;
        let digest: [u8; 32] = Sha256::digest(&body).into();
        if digest != request.expected_sha256 {
            return Err(OtaUploadError::Device(operation_error(
                "invalid_ota_image",
                "digest mismatch",
            )));
        }
        self.uploaded = body;
        Ok(())
    }
}

struct MockIo {
    chunks: VecDeque<Result<Vec<u8>, BodyReadError>>,
    read_calls: usize,
    response_status: Option<String>,
    response_body: Vec<u8>,
    fail_write: bool,
}

impl MockIo {
    fn new(body: &[u8]) -> Self {
        let mut chunks = VecDeque::new();
        if !body.is_empty() {
            chunks.push_back(Ok(body.to_vec()));
        }
        Self {
            chunks,
            read_calls: 0,
            response_status: None,
            response_body: Vec::new(),
            fail_write: false,
        }
    }

    fn with_chunks(chunks: Vec<Result<Vec<u8>, BodyReadError>>) -> Self {
        Self {
            chunks: chunks.into(),
            read_calls: 0,
            response_status: None,
            response_body: Vec::new(),
            fail_write: false,
        }
    }
}

impl RequestIo for MockIo {
    fn read_chunk(
        &mut self,
        buf: &mut [u8],
        _serial: &mut LoaderSerialStatus,
    ) -> Result<usize, BodyReadError> {
        self.read_calls += 1;
        let Some(next) = self.chunks.pop_front() else {
            return Ok(0);
        };
        let chunk = next?;
        let count = chunk.len().min(buf.len());
        buf[..count].copy_from_slice(&chunk[..count]);
        if count < chunk.len() {
            self.chunks.push_front(Ok(chunk[count..].to_vec()));
        }
        Ok(count)
    }

    fn write_response(&mut self, status: &str, body: &[u8]) -> Result<(), &'static str> {
        if self.fail_write {
            return Err("mock response write failed");
        }
        self.response_status = Some(status.into());
        self.response_body = body.to_vec();
        Ok(())
    }
}

fn controller() -> BootController {
    BootController::new(ControllerConfig {
        epoch: TEST_EPOCH.into(),
        mac_address: MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
        current_mac_address: MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
        arch_name: "aarch64",
        loader_version: "0.1.0",
        hardware: LoaderHardwareInfo::default(),
        max_kernel_bytes: MAX_IMAGE_BYTES,
        max_initramfs_bytes: MAX_IMAGE_BYTES,
        serial: LoaderSerialStatus {
            serial_id: TEST_EPOCH.into(),
            ready: true,
            parameters: Some(SerialParameters::default()),
            binding: None,
            error: None,
        },
    })
}

fn send<B: BootBackend>(
    controller: &mut BootController,
    boot: &mut B,
    ota: Option<&mut dyn OtaBackend>,
    raw_headers: &str,
    body: &[u8],
) -> (Result<SessionAction<B::Execution>, &'static str>, MockIo) {
    let mut io = MockIo::new(body);
    let result = handle_request(controller, boot, ota, raw_headers.as_bytes(), &mut io);
    (result, io)
}

fn image_desc(data: &[u8]) -> DeviceBootImage {
    DeviceBootImage {
        size: data.len() as u64,
        sha256: hex_encode(&Sha256::digest(data)),
    }
}

fn grant_serial(controller: &mut BootController, boot: &mut MockBoot) {
    let body = serde_json::to_vec(&SerialBinding {
        serial_id: TEST_EPOCH.into(),
        binding_id: TEST_BINDING.into(),
        mode: SerialBindingMode::Bound,
    })
    .unwrap();
    let headers = format!(
        "POST /api/v1/serial/continue HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let (result, io) = send(controller, boot, None, &headers, &body);
    assert!(matches!(result, Ok(SessionAction::None)));
    assert_eq!(io.response_status.as_deref(), Some("200 OK"));
}

fn create_and_upload_ready_job(
    controller: &mut BootController,
    boot: &mut MockBoot,
    id: &str,
    kernel: &[u8],
    initramfs: Option<&[u8]>,
) {
    let manifest = DeviceBootJob {
        boot_id: id.into(),
        kernel: image_desc(kernel),
        initramfs: initramfs.map(image_desc),
        dtb: None,
        cmdline: Some("console=ttyS0".into()),
    };
    let manifest_body = serde_json::to_vec(&manifest).unwrap();
    let headers = format!(
        "POST /api/v1/boot/jobs HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: {}\r\n\r\n",
        manifest_body.len()
    );
    let (result, io) = send(controller, boot, None, &headers, &manifest_body);
    assert!(matches!(result, Ok(SessionAction::None)));
    assert_eq!(io.response_status.as_deref(), Some("201 Created"));

    let k_sha = hex_encode(&Sha256::digest(kernel));
    let k_headers = format!(
        "PUT /api/v1/boot/jobs/{id}/kernel HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Image-Sha256: \
         {k_sha}\r\nContent-Length: {}\r\n\r\n",
        kernel.len()
    );
    let (result, io) = send(controller, boot, None, &k_headers, kernel);
    assert!(matches!(result, Ok(SessionAction::None)));
    assert_eq!(io.response_status.as_deref(), Some("200 OK"));

    if let Some(initramfs) = initramfs {
        let i_sha = hex_encode(&Sha256::digest(initramfs));
        let i_headers = format!(
            "PUT /api/v1/boot/jobs/{id}/initramfs HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
             {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Image-Sha256: \
             {i_sha}\r\nContent-Length: {}\r\n\r\n",
            initramfs.len()
        );
        let (result, io) = send(controller, boot, None, &i_headers, initramfs);
        assert!(matches!(result, Ok(SessionAction::None)));
        assert_eq!(io.response_status.as_deref(), Some("200 OK"));
    }
}

#[test]
fn admission_and_protocol_gates_reject_before_reading_body() {
    let mut ctrl = controller();
    let mut boot = MockBoot::default();
    let mut ota = MockOta {
        trial: true,
        ..MockOta::default()
    };

    let missing_proto = format!(
        "POST /api/v1/boot/jobs HTTP/1.1\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: \
         128\r\n\r\n"
    );
    let (_, io) = send(&mut ctrl, &mut boot, Some(&mut ota), &missing_proto, b"x");
    assert_eq!(io.read_calls, 0);
    assert_eq!(io.response_status.as_deref(), Some("400 Bad Request"));
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "unsupported_protocol");

    let stale_epoch = format!(
        "POST /api/v1/boot/jobs HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: stale\r\nContent-Length: 128\r\n\r\n"
    );
    let (_, io) = send(&mut ctrl, &mut boot, Some(&mut ota), &stale_epoch, b"x");
    assert_eq!(io.read_calls, 0);
    assert_eq!(io.response_status.as_deref(), Some("409 Conflict"));
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "boot_epoch_mismatch");

    let trial_blocked = format!(
        "POST /api/v1/boot/jobs HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: 128\r\n\r\n"
    );
    let (_, io) = send(&mut ctrl, &mut boot, Some(&mut ota), &trial_blocked, b"x");
    assert_eq!(io.read_calls, 0);
    assert_eq!(io.response_status.as_deref(), Some("409 Conflict"));
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "ota_trial_requires_confirmation");

    let (_, io) = send(
        &mut ctrl,
        &mut boot,
        Some(&mut ota),
        "GET /api/v1/status HTTP/1.1\r\nX-Boot-Epoch: stale\r\n\r\n",
        b"",
    );
    assert_eq!(io.response_status.as_deref(), Some("200 OK"));
}

#[test]
fn no_ota_reports_null_and_rejects_ota_endpoints() {
    let mut ctrl = controller();
    let mut boot = MockBoot::default();

    let (_, io) = send(
        &mut ctrl,
        &mut boot,
        None,
        "GET /api/v1/status HTTP/1.1\r\n\r\n",
        b"",
    );
    assert_eq!(io.response_status.as_deref(), Some("200 OK"));
    let status: LoaderDeviceStatus = serde_json::from_slice(&io.response_body).unwrap();
    assert!(status.ota.is_none());
    assert_eq!(status.arch, "aarch64");
    let caps = status.boot_capabilities.expect("boot_capabilities");
    assert_eq!(caps.max_kernel_bytes, MAX_IMAGE_BYTES as u64);

    for req in [
        "GET /api/v1/ota/status HTTP/1.1\r\n\r\n".into(),
        format!(
            "POST /api/v1/ota/confirm HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
             {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: 10\r\n\r\n"
        ),
        format!(
            "PUT /api/v1/ota/image HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
             {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: 10\r\n\r\n"
        ),
    ] {
        let (_, io) = send(&mut ctrl, &mut boot, None, &req, b"0123456789");
        assert_eq!(io.read_calls, 0);
        assert_eq!(
            io.response_status.as_deref(),
            Some("503 Service Unavailable")
        );
        let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
        assert_eq!(err.code, "ota_unavailable");
    }
}

#[test]
fn upload_preflight_and_failed_job_replay_skip_body_reads() {
    let mut ctrl = controller();
    let mut boot = MockBoot::default();
    let kernel = b"kernel-bytes";
    let manifest = serde_json::to_vec(&DeviceBootJob {
        boot_id: "job-1".into(),
        kernel: image_desc(kernel),
        initramfs: None,
        dtb: None,
        cmdline: None,
    })
    .unwrap();
    let create = format!(
        "POST /api/v1/boot/jobs HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: {}\r\n\r\n",
        manifest.len()
    );
    let (result, io) = send(&mut ctrl, &mut boot, None, &create, &manifest);
    assert!(matches!(result, Ok(SessionAction::None)));
    assert_eq!(io.response_status.as_deref(), Some("201 Created"));

    let bad_sha = format!(
        "PUT /api/v1/boot/jobs/job-1/kernel HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Image-Sha256: \
         {}\r\nContent-Length: {}\r\n\r\n",
        "00".repeat(32),
        kernel.len()
    );
    let (_, io) = send(&mut ctrl, &mut boot, None, &bad_sha, kernel);
    assert_eq!(io.read_calls, 0);
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "image_digest_mismatch");

    let start = format!(
        "POST /api/v1/boot/jobs/job-1/start HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Serial-Binding: \
         {TEST_BINDING}\r\n\r\n"
    );
    let (_, io) = send(&mut ctrl, &mut boot, None, &start, b"");
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "image_digest_mismatch");
}

#[test]
fn start_write_failure_cancels_execution_and_keeps_job_ready() {
    let mut ctrl = controller();
    let mut boot = MockBoot::default();
    grant_serial(&mut ctrl, &mut boot);
    create_and_upload_ready_job(&mut ctrl, &mut boot, "job-ok", b"kern", Some(b"init"));

    let start = format!(
        "POST /api/v1/boot/jobs/job-ok/start HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Serial-Binding: \
         {TEST_BINDING}\r\n\r\n"
    );
    let mut fail_io = MockIo::new(b"");
    fail_io.fail_write = true;
    let err = handle_request(&mut ctrl, &mut boot, None, start.as_bytes(), &mut fail_io);
    assert!(err.is_err());
    assert_eq!(boot.cancelled.get(), 1);
    assert_eq!(boot.dropped.get(), 1);
    assert_eq!(ctrl.status_for("job-ok").unwrap().phase, "ready");

    let (result, io) = send(&mut ctrl, &mut boot, None, &start, b"");
    assert!(matches!(result, Ok(SessionAction::Boot { .. })));
    assert_eq!(io.response_status.as_deref(), Some("202 Accepted"));
    drop(result);
    assert_eq!(boot.cancelled.get(), 1);
    assert_eq!(boot.dropped.get(), 2);
}

#[test]
fn ota_confirm_and_stream_upload_return_expected_actions() {
    let mut ctrl = controller();
    let mut boot = MockBoot::default();
    let mut ota = MockOta {
        trial: true,
        ..MockOta::default()
    };

    let confirm_body = br#"{"update_id":"01234567-89ab-cdef-0123-456789abcdef"}"#;
    let confirm = format!(
        "POST /api/v1/ota/confirm HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Update-Source: \
         server\r\nContent-Length: {}\r\n\r\n",
        confirm_body.len()
    );
    let (result, io) = send(&mut ctrl, &mut boot, Some(&mut ota), &confirm, confirm_body);
    assert!(matches!(result, Ok(SessionAction::None)));
    assert_eq!(io.response_status.as_deref(), Some("200 OK"));
    assert!(ota.confirmed);

    let image = b"ota-payload";
    let sha = hex_encode(&Sha256::digest(image));
    let upload = format!(
        "PUT /api/v1/ota/image HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Update-Source: \
         server\r\nX-Update-ID: 01234567-89ab-cdef-0123-456789abcdef\r\nX-Image-Sha256: \
         {sha}\r\nContent-Length: {}\r\n\r\n",
        image.len()
    );
    let (result, io) = send(&mut ctrl, &mut boot, Some(&mut ota), &upload, image);
    assert!(matches!(result, Ok(SessionAction::Reset)));
    assert_eq!(io.response_status.as_deref(), Some("202 Accepted"));
    assert_eq!(ota.uploaded, image);
}

#[test]
fn read_exact_body_handles_chunk_boundaries_eof_and_overflow() {
    let mut io = MockIo::with_chunks(vec![Ok(b"lo".to_vec()), Ok(b"ader".to_vec())]);
    let mut serial = controller().serial().clone();
    let data = {
        let mut source = IoBodySource {
            io: &mut io,
            serial: &mut serial,
        };
        read_exact_body(8, b"ax", Some(FileKind::Kernel), &mut source).unwrap()
    };
    assert_eq!(data, b"axloader");

    let mut eof_io = MockIo::with_chunks(vec![Ok(b"1".to_vec())]);
    let eof_err = {
        let mut source = IoBodySource {
            io: &mut eof_io,
            serial: &mut serial,
        };
        read_exact_body(4, b"0", None, &mut source)
    };
    assert_eq!(eof_err, Err(BodyReadError::UnexpectedEof));
    let mut noop = |_buf: &mut [u8]| Ok(0);
    let mut source = FnBodySource(&mut noop);
    assert_eq!(
        read_exact_body(2, b"123", None, &mut source),
        Err(BodyReadError::Overflow)
    );
}

#[test]
fn parses_strict_axloader_seed_bootarg() {
    assert_eq!(
        parse_axloader_seed("console=ttyS0 axloader.seed=00112233445566778899aabbccddeeff"),
        Some([
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff
        ])
    );
    assert!(parse_axloader_seed("axloader.seed=00112233445566778899AABBCCDDEEFF").is_some());
    assert_eq!(parse_axloader_seed("console=ttyS0"), None);
    assert_eq!(
        parse_axloader_seed("-- axloader.seed=00112233445566778899aabbccddeeff"),
        None
    );
    assert_eq!(
        parse_axloader_seed("axloader.seed axloader.seed=00112233445566778899aabbccddeeff"),
        None
    );
    assert_eq!(parse_axloader_seed("axloader.seed=short"), None);
    assert_eq!(
        parse_axloader_seed("axloader.seed=00112233445566778899aabbccddeefg"),
        None
    );
    assert_eq!(
        parse_axloader_seed(
            "axloader.seed=00112233445566778899aabbccddeeff \
             axloader.seed=ffeeddccbbaa99887766554433221100"
        ),
        None
    );
    assert_eq!(
        parse_axloader_seed("other.axloader.seed=00112233445566778899aabbccddeeff"),
        None
    );
}

#[test]
fn serial_beacon_frame_matches_protocol() {
    let frame = format_serial_beacon_frame(TEST_EPOCH).unwrap();
    assert_eq!(frame.len(), SERIAL_BEACON_FRAME_LEN);
    assert_eq!(
        frame.as_slice(),
        format!("\nAXLOADER-SERIAL/1 {TEST_EPOCH}\n").as_bytes()
    );
    for wire in [
        frame.to_vec(),
        format!("\r\nAXLOADER-SERIAL/1 {TEST_EPOCH}\r\n").into_bytes(),
    ] {
        let mut decoder = SerialFrameDecoder::default();
        let decoded: Vec<_> = wire.into_iter().filter_map(|b| decoder.push(b)).collect();
        assert_eq!(
            decoded,
            [*TEST_EPOCH.as_bytes().first_chunk::<32>().unwrap()]
        );
    }

    for invalid in [
        "short",
        "0123456789ABCDEF0123456789ABCDEF",
        "0123456789abcdef0123456789abcdeg",
    ] {
        assert_eq!(
            format_serial_beacon_frame(invalid),
            Err(SerialProtocolError::InvalidId)
        );
    }
}

#[test]
fn serial_beacon_policy_handles_bound_unready_and_invalid_states() {
    let mut ctrl = controller();
    assert_eq!(ctrl.serial_beacon_id(), Some(TEST_EPOCH));
    assert_eq!(beacon_serial_id(ctrl.serial(), false), Some(TEST_EPOCH));
    assert_eq!(beacon_serial_id(ctrl.serial(), true), Some(TEST_EPOCH));
    assert!(!is_serial_bound(ctrl.serial()));

    let mut unready = ctrl.serial().clone();
    unready.ready = false;
    assert_eq!(beacon_serial_id(&unready, false), None);
    assert_eq!(beacon_serial_id(&unready, true), Some(TEST_EPOCH));

    let mut no_params = ctrl.serial().clone();
    no_params.parameters = None;
    assert_eq!(beacon_serial_id(&no_params, true), None);

    let mut bad_params = ctrl.serial().clone();
    bad_params.parameters = Some(SerialParameters {
        baud_rate: 0,
        ..SerialParameters::default()
    });
    assert_eq!(beacon_serial_id(&bad_params, true), None);

    let mut bad_id = ctrl.serial().clone();
    bad_id.serial_id = "UPPERCASE00000000000000000000000".into();
    assert_eq!(beacon_serial_id(&bad_id, true), None);

    let mut direct_bound = ctrl.serial().clone();
    direct_bound.binding = Some(SerialBinding {
        serial_id: TEST_EPOCH.into(),
        binding_id: TEST_BINDING.into(),
        mode: SerialBindingMode::Direct,
    });
    assert_eq!(beacon_serial_id(&direct_bound, true), None);
    assert!(!is_serial_bound(&direct_bound));

    let mut boot = MockBoot::default();
    grant_serial(&mut ctrl, &mut boot);
    assert_eq!(ctrl.serial_beacon_id(), None);
    assert_eq!(beacon_serial_id(ctrl.serial(), true), None);
    assert!(is_serial_bound(ctrl.serial()));
}

#[test]
fn dtb_upload_flow_and_unsupported_capability_are_enforced() {
    let kernel = b"kern";
    let initramfs = b"init";
    let dtb = b"fdt-bytes";
    let manifest_body = serde_json::to_vec(&DeviceBootJob {
        boot_id: "job-dtb".into(),
        kernel: image_desc(kernel),
        initramfs: Some(image_desc(initramfs)),
        dtb: Some(image_desc(dtb)),
        cmdline: Some("\\".repeat(httpboot_protocol::MAX_HOST_CMDLINE_BYTES)),
    })
    .unwrap();
    let create = format!(
        "POST /api/v1/boot/jobs HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nContent-Length: {}\r\n\r\n",
        manifest_body.len()
    );

    let mut unsupported = controller();
    unsupported.set_boot_capabilities(BootCapabilities {
        dtb: false,
        max_kernel_bytes: MAX_IMAGE_BYTES as u64,
        entry_el: None,
    });
    let mut boot = MockBoot::default();
    let (_, io) = send(&mut unsupported, &mut boot, None, &create, &manifest_body);
    assert_eq!(io.response_status.as_deref(), Some("409 Conflict"));
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "dtb_unsupported");
    assert!(!unsupported.busy());

    let mut ctrl = controller();
    ctrl.set_boot_capabilities(BootCapabilities {
        dtb: true,
        max_kernel_bytes: MAX_IMAGE_BYTES as u64,
        entry_el: Some(1),
    });
    grant_serial(&mut ctrl, &mut boot);
    // The header read includes only the first part of this escaped manifest.
    assert!(manifest_body.len() > crate::http_control::MAX_HEADER_BYTES);
    let mut io = MockIo::new(&[create.as_bytes(), &manifest_body].concat());
    let result = super::read_and_handle_request(&mut ctrl, &mut boot, None, &mut io);
    assert!(matches!(result, Ok(SessionAction::None)));
    assert_eq!(io.response_status.as_deref(), Some("201 Created"));
    let status: DeviceBootStatus = serde_json::from_slice(&io.response_body).unwrap();
    assert!(!status.dtb_received);

    for (name, bytes) in [
        ("kernel", kernel.as_slice()),
        ("initramfs", initramfs.as_slice()),
    ] {
        let req = format!(
            "PUT /api/v1/boot/jobs/job-dtb/{name} HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
             {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Image-Sha256: \
             {}\r\nContent-Length: {}\r\n\r\n",
            hex_encode(&Sha256::digest(bytes)),
            bytes.len()
        );
        let (_, io) = send(&mut ctrl, &mut boot, None, &req, bytes);
        assert_eq!(io.response_status.as_deref(), Some("200 OK"));
    }

    let start = format!(
        "POST /api/v1/boot/jobs/job-dtb/start HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Serial-Binding: \
         {TEST_BINDING}\r\n\r\n"
    );
    let (_, io) = send(&mut ctrl, &mut boot, None, &start, b"");
    assert_eq!(io.response_status.as_deref(), Some("409 Conflict"));
    let err: DeviceOperationError = serde_json::from_slice(&io.response_body).unwrap();
    assert_eq!(err.code, "dtb_not_uploaded");

    let dtb_req = format!(
        "PUT /api/v1/boot/jobs/job-dtb/dtb HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Image-Sha256: \
         {}\r\nContent-Length: {}\r\n\r\n",
        hex_encode(&Sha256::digest(dtb)),
        dtb.len()
    );
    let (_, io) = send(&mut ctrl, &mut boot, None, &dtb_req, dtb);
    assert_eq!(io.response_status.as_deref(), Some("200 OK"));
    let status: DeviceBootStatus = serde_json::from_slice(&io.response_body).unwrap();
    assert!(status.dtb_received);
    assert_eq!(status.phase, "ready");

    let (result, io) = send(&mut ctrl, &mut boot, None, &start, b"");
    assert!(matches!(result, Ok(SessionAction::Boot { .. })));
    assert_eq!(io.response_status.as_deref(), Some("202 Accepted"));
    assert_eq!(boot.last_dtb.as_deref(), Some(dtb.as_slice()));
}

#[test]
fn streamed_dtb_replays_the_first_transport_failure() {
    let dtb = b"tree";
    let request = format!(
        "PUT /api/v1/boot/jobs/stream/dtb HTTP/1.1\r\n{DEVICE_PROTOCOL_VERSION_HEADER}: \
         {DEVICE_PROTOCOL_VERSION}\r\nX-Boot-Epoch: {TEST_EPOCH}\r\nX-Image-Sha256: \
         {}\r\nContent-Length: {}\r\n\r\n",
        image_desc(dtb).sha256,
        dtb.len()
    );
    for (error, code) in [
        (BodyReadError::Io("timeout"), "image_receive_failed"),
        (BodyReadError::UnexpectedEof, "image_size_mismatch"),
        (BodyReadError::Overflow, "image_size_mismatch"),
        (BodyReadError::OutOfMemory, "image_load_failed"),
    ] {
        let mut ctrl = controller();
        ctrl.set_boot_capabilities(BootCapabilities {
            dtb: true,
            max_kernel_bytes: MAX_IMAGE_BYTES as u64,
            entry_el: None,
        });
        ctrl.create(DeviceBootJob {
            boot_id: "stream".into(),
            kernel: image_desc(b"kernel"),
            dtb: Some(image_desc(dtb)),
            initramfs: None,
            cmdline: None,
        })
        .unwrap();
        let mut boot = MockBoot {
            stream_dtb: true,
            ..MockBoot::default()
        };
        let mut io = MockIo::with_chunks(vec![Ok(vec![dtb[0]]), Err(error)]);
        let result = handle_request(&mut ctrl, &mut boot, None, request.as_bytes(), &mut io);
        if let BodyReadError::Io(reason) = error {
            assert!(matches!(result, Err(e) if e == reason));
            assert!(io.response_status.is_none());
        } else {
            assert!(matches!(result, Ok(SessionAction::None)));
            assert_eq!(
                serde_json::from_slice::<DeviceOperationError>(&io.response_body)
                    .unwrap()
                    .code,
                code
            );
        }
        let (_, replay) = send(&mut ctrl, &mut boot, None, &request, dtb);
        assert_eq!(replay.read_calls, 0);
        assert_eq!(
            serde_json::from_slice::<DeviceOperationError>(&replay.response_body)
                .unwrap()
                .code,
            code
        );
        assert!(!ctrl.has_published_dtb());
    }
}
