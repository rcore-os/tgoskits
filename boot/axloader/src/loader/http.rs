//! Native UEFI adapters for the shared HTTP session and OTA state machine.
use alloc::boxed::Box;

use axloader::{
    boot_job::operation_error,
    http_session::{
        BodyReadError, BootController, OtaBackend, OtaUploadError, OtaUploadRequest, RequestIo,
        SessionAction, read_and_handle_request,
    },
    ota::OtaController,
};
use httpboot_protocol::{DeviceOperationError, LoaderOtaState, OtaSource};

use super::{boot_server::UefiBackend, execution::BootExecution};

const OTA_STREAM_CHUNK_BYTES: usize = 8192;

pub enum Action {
    None,
    Reset,
    Boot(Box<BootExecution>),
}

struct UefiOta<'a>(&'a mut OtaController);

impl OtaBackend for UefiOta<'_> {
    fn trial(&self) -> bool {
        self.0.trial()
    }

    fn protocol_state(&self) -> LoaderOtaState {
        self.0.protocol_state()
    }

    fn status_json(&self) -> serde_json::Value {
        self.0.status_json()
    }

    fn confirm(&mut self, update_id: &str, source: OtaSource) -> Result<(), DeviceOperationError> {
        self.0.confirm(update_id, source).map_err(|_| {
            operation_error(
                "ota_confirmation_conflict",
                "OTA update ID or source does not match the pending trial",
            )
        })
    }

    fn next_direct_id(&self, digest: &[u8; 32]) -> [u8; 36] {
        self.0.next_direct_id(digest)
    }

    fn upload_image(
        &mut self,
        request: &OtaUploadRequest,
        initial: &[u8],
        read_chunk: &mut dyn FnMut(&mut [u8]) -> Result<usize, BodyReadError>,
    ) -> Result<(), OtaUploadError> {
        let Ok((disk, mut writer)) = self.0.start_update(request.length) else {
            return Err(OtaUploadError::Device(operation_error(
                "ota_state_conflict",
                "OTA storage is not ready for another update",
            )));
        };
        if writer.write(initial).is_err() {
            self.0.record_failure("image_write_failed");
            return Err(OtaUploadError::Io("OTA image write failed"));
        }
        let mut written = initial.len();
        let mut chunk = [0_u8; OTA_STREAM_CHUNK_BYTES];
        while written < request.length {
            let limit = (request.length - written).min(chunk.len());
            let count = match read_chunk(&mut chunk[..limit]) {
                Ok(count) => count,
                Err(BodyReadError::UnexpectedEof) => 0,
                Err(BodyReadError::Overflow) => {
                    self.0.record_failure("image_receive_failed");
                    return Err(OtaUploadError::Device(operation_error(
                        "invalid_request",
                        "request body exceeds Content-Length",
                    )));
                }
                Err(BodyReadError::OutOfMemory) => {
                    self.0.record_failure("image_receive_failed");
                    return Err(OtaUploadError::Device(operation_error(
                        "image_load_failed",
                        "insufficient resources while receiving OTA upload",
                    )));
                }
                Err(BodyReadError::Io(reason)) => {
                    self.0.record_failure("image_receive_failed");
                    return Err(OtaUploadError::Io(reason));
                }
            };
            if count == 0 {
                self.0.record_failure("short_image_upload");
                return Err(OtaUploadError::Device(operation_error(
                    "image_receive_failed",
                    "OTA upload ended before Content-Length bytes",
                )));
            }
            if writer.write(&chunk[..count]).is_err() {
                self.0.record_failure("image_write_failed");
                return Err(OtaUploadError::Io("OTA image write failed"));
            }
            written += count;
        }
        if self
            .0
            .finish_update(
                disk,
                writer,
                request.expected_sha256,
                request.update_id,
                request.source,
                request.version.as_deref(),
            )
            .is_err()
        {
            self.0
                .record_failure("image_digest_or_efi_validation_failed");
            return Err(OtaUploadError::Device(operation_error(
                "invalid_ota_image",
                "OTA image digest, checksum or EFI structure is invalid",
            )));
        }
        #[cfg(feature = "qemu-fail-202-write")]
        if request.version.as_deref() == Some("qemu-ota-response-write-failure") {
            crate::logln!("loader_ota_response_write_failure_injected");
            return Err(OtaUploadError::Io("injected OTA response write failure"));
        }
        Ok(())
    }
}

pub(super) fn handle_http(
    io: &mut impl RequestIo,
    ota: &mut Option<OtaController>,
    controller: &mut BootController,
    backend: &mut UefiBackend,
) -> Result<Action, &'static str> {
    let mut uefi_ota = ota.as_mut().map(UefiOta);
    let ota_backend = uefi_ota
        .as_mut()
        .map(|backend| backend as &mut dyn OtaBackend);
    let action = read_and_handle_request(controller, backend, ota_backend, io);
    #[cfg(target_arch = "riscv64")]
    if backend.uploaded.is_some() && !controller.has_published_dtb() {
        backend.restore();
    }
    Ok(match action? {
        SessionAction::None => Action::None,
        SessionAction::Reset => Action::Reset,
        SessionAction::Boot { execution } => Action::Boot(Box::new(execution)),
    })
}
