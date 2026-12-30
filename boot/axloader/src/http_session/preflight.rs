//! Pre-allocation protocol, admission, and upload validation for HTTP requests.

use alloc::{format, string::String};

use httpboot_protocol::{DeviceOperationError, OtaSource};

use super::{BootController, OtaBackend, OtaUploadRequest};
use crate::{
    boot_job::{FileKind, operation_error},
    http_control::{
        MAX_HEADER_BYTES, MAX_IMAGE_BYTES, MAX_SERIAL_BINDING_BYTES, RequestHead, Route,
        route as control_route, validate_body_length, validate_request_protocol,
    },
    integrity,
};

pub(super) enum PreflightPlan<'a> {
    Route(Route<'a>),
    Upload {
        id: &'a str,
        kind: FileKind,
        expected_size: usize,
    },
    OtaUpload(OtaUploadRequest),
}

pub(super) fn preflight<'a>(
    controller: &mut BootController,
    ota: Option<&dyn OtaBackend>,
    head: &'a RequestHead,
    initial: &[u8],
) -> Result<PreflightPlan<'a>, DeviceOperationError> {
    validate_request_protocol(head)?;
    let selected_route = control_route(head.method.as_str(), head.path.as_str());
    let ota_trial = ota.is_some_and(OtaBackend::trial);
    selected_route
        .check_admission(head.header("x-boot-epoch"), controller.epoch(), ota_trial)
        .map_err(|error| error.device_error())?;

    if let Route::BootJobUpload { id, .. } | Route::BootJobStart { id } = selected_route
        && let Some(error) = controller.failure(id)?
    {
        return Err(error.clone());
    }

    let upload_plan = match selected_route {
        Route::BootJobUpload { id, kind } => {
            Some(preflight_upload(controller, head, initial, id, kind)?)
        }
        _ => None,
    };

    validate_body_length(
        head.method.as_str(),
        head.path.as_str(),
        head.content_length,
        initial.len(),
        controller.max_initramfs_bytes(),
    )
    .map_err(|code| operation_error(code, code))?;

    match selected_route {
        Route::SerialContinue => {
            if head.content_length == 0 || head.content_length > MAX_SERIAL_BINDING_BYTES {
                return Err(operation_error(
                    "invalid_serial_binding",
                    "serial binding body must be 1-1024 bytes",
                ));
            }
        }
        Route::OtaConfirm => {
            if ota.is_none() {
                return Err(ota_unavailable_error());
            }
            if head.content_length == 0 || head.content_length > MAX_SERIAL_BINDING_BYTES {
                return Err(operation_error(
                    "invalid_ota_confirmation",
                    "OTA confirmation body must be 1-1024 bytes",
                ));
            }
        }
        Route::OtaImage => {
            let Some(ota) = ota else {
                return Err(ota_unavailable_error());
            };
            let request = preflight_ota_image(controller, ota, head, initial)?;
            return Ok(PreflightPlan::OtaUpload(request));
        }
        Route::BootJobCreate => {
            if head.content_length == 0 || head.content_length > MAX_HEADER_BYTES {
                return Err(operation_error(
                    "invalid_boot_manifest",
                    "boot manifest body is empty or too large",
                ));
            }
        }
        Route::OtaStatus => {
            if ota.is_none() {
                return Err(ota_unavailable_error());
            }
        }
        _ if ota.is_none() && head.path.starts_with("/api/v1/ota/") => {
            return Err(ota_unavailable_error());
        }
        _ => {}
    }

    if let Some((id, kind, expected_size)) = upload_plan {
        return Ok(PreflightPlan::Upload {
            id,
            kind,
            expected_size,
        });
    }
    Ok(PreflightPlan::Route(selected_route))
}

pub(super) fn ota_unavailable_error() -> DeviceOperationError {
    operation_error(
        "ota_unavailable",
        "OTA control is unavailable from this loader",
    )
}

fn preflight_upload<'a>(
    controller: &mut BootController,
    head: &RequestHead,
    initial: &[u8],
    id: &'a str,
    kind: FileKind,
) -> Result<(&'a str, FileKind, usize), DeviceOperationError> {
    let (expected_size, expected_digest) = {
        let descriptor = controller.descriptor(id, kind)?;
        (
            descriptor.size,
            integrity::decode_sha256(&descriptor.sha256),
        )
    };
    if head.content_length as u64 != expected_size {
        let error = operation_error(
            "image_size_mismatch",
            format!(
                "upload length {} does not match declared length {expected_size}",
                head.content_length
            ),
        );
        let _ = controller.fail(id, error.clone());
        return Err(error);
    }
    if head.ota_image_sha256() != expected_digest {
        let error = operation_error(
            "image_digest_mismatch",
            "X-Image-Sha256 does not match the boot manifest",
        );
        let _ = controller.fail(id, error.clone());
        return Err(error);
    }
    if initial.len() > head.content_length {
        let error = operation_error(
            "image_size_mismatch",
            format!(
                "upload exceeded declared length {}: received at least {}",
                head.content_length,
                initial.len()
            ),
        );
        let _ = controller.fail(id, error.clone());
        return Err(error);
    }
    Ok((id, kind, head.content_length))
}

fn preflight_ota_image(
    controller: &BootController,
    ota: &dyn OtaBackend,
    head: &RequestHead,
    initial: &[u8],
) -> Result<OtaUploadRequest, DeviceOperationError> {
    if ota.trial() {
        return Err(operation_error(
            "ota_trial_requires_confirmation",
            "OTA trial requires confirmation before another update",
        ));
    }
    if controller.busy() {
        return Err(operation_error(
            "boot_job_busy",
            "a boot job is active during OTA upload",
        ));
    }
    let length = head.content_length;
    if length == 0 || length > MAX_IMAGE_BYTES {
        return Err(operation_error(
            "image_too_large",
            "OTA image is empty or exceeds the device limit",
        ));
    }
    let expected_sha256 = head.ota_image_sha256().ok_or_else(|| {
        operation_error("invalid_ota_image", "X-Image-Sha256 is missing or invalid")
    })?;
    if initial.len() > length {
        return Err(operation_error(
            "invalid_request",
            "request body exceeds Content-Length",
        ));
    }
    let source = head
        .ota_source()
        .map_err(|message| operation_error("invalid_ota_source", message))?;
    let version = head
        .ota_image_version()
        .map_err(|message| operation_error("invalid_ota_image_version", message))?
        .map(String::from);
    let update_id = match source {
        OtaSource::Server => head.ota_update_id().ok_or_else(|| {
            operation_error(
                "invalid_ota_update_id",
                "server OTA upload requires a valid X-Update-ID",
            )
        })?,
        OtaSource::Direct => ota.next_direct_id(&expected_sha256),
    };
    Ok(OtaUploadRequest {
        length,
        expected_sha256,
        update_id,
        version,
        source,
    })
}
