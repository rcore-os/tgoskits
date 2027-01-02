//! Route handlers executed after request preflight succeeds.

use alloc::format;

use httpboot_protocol::{DeviceBootJob, SerialBinding};

use super::{
    BootBackend, BootController, OtaBackend, OtaUploadError, OtaUploadRequest, RequestIo,
    SessionAction,
    preflight::{PreflightPlan, ota_unavailable_error},
    wire::{
        BodyReadError, IoBodySource, encode_json, file_label, read_control_body, read_exact_body,
        write_error, write_json,
    },
};
use crate::{
    boot_job::{FileKind, operation_error},
    http_control::{
        RequestHead, Route, commit_after_successful_write_with, parse_update_id,
        qemu_202_write_failure,
    },
};

pub(super) fn dispatch<B, IO>(
    controller: &mut BootController,
    boot: &mut B,
    ota: Option<&mut dyn OtaBackend>,
    head: &RequestHead,
    initial: &[u8],
    plan: PreflightPlan<'_>,
    io: &mut IO,
) -> Result<SessionAction<B::Execution>, &'static str>
where
    B: BootBackend,
    IO: RequestIo,
{
    match plan {
        PreflightPlan::OtaUpload(request) => {
            let Some(ota) = ota else {
                return write_error(io, &ota_unavailable_error());
            };
            handle_ota_upload(controller, ota, &request, initial, io)
        }
        PreflightPlan::Upload {
            id,
            kind,
            expected_size,
        } => {
            if matches!(kind, FileKind::Dtb) {
                let image = match controller.descriptor(id, kind) {
                    Ok(image) => image.clone(),
                    Err(error) => return write_error(io, &error),
                };
                // Preserve the transport error before the firmware callback
                // translates it to a target-specific failure.
                let mut read_error = None;
                let received = boot.receive_dtb(&image, &mut |buf| {
                    let mut source = IoBodySource {
                        io,
                        serial: controller.serial_mut(),
                    };
                    super::wire::read_body_into(buf, initial, Some(kind), &mut source)
                        .inspect_err(|error| read_error = Some(*error))
                });
                if let Some(error) = read_error {
                    return handle_upload_read_error(
                        controller,
                        id,
                        file_label(kind),
                        expected_size,
                        error,
                        io,
                    );
                }
                if let Some(result) = received {
                    if let Err(error) = result {
                        let _ = controller.fail(id, error.clone());
                        return write_error(io, &error);
                    }
                    controller.mark_dtb_published();
                    return write_json(io, "200 OK", &controller.status());
                }
            } else if boot.requires_dtb_first()
                && controller.status().is_some_and(|s| !s.dtb_received)
            {
                return write_error(
                    io,
                    &operation_error("dtb_not_uploaded", "upload the DTB before other files"),
                );
            }
            handle_upload(controller, id, kind, expected_size, initial, io)
        }
        PreflightPlan::Route(selected_route) => match selected_route {
            Route::DeviceStatus => {
                let status = controller.device_status(ota.as_deref());
                write_json(io, "200 OK", &status)
            }
            Route::OtaStatus => {
                let Some(ota) = ota else {
                    return write_error(io, &ota_unavailable_error());
                };
                write_json(io, "200 OK", &ota.status_json())
            }
            Route::BootJobStatus { id } => match controller.status_for(id) {
                Ok(status) => write_json(io, "200 OK", &status),
                Err(error) => write_error(io, &error),
            },
            Route::SerialContinue => handle_serial_continue(controller, head, initial, io),
            Route::SerialBindingRevoke { id } => {
                if controller.serial_mut().revoke(id).is_ok() {
                    io.write_response("200 OK", b"{}")?;
                    Ok(SessionAction::None)
                } else {
                    write_error(
                        io,
                        &operation_error(
                            "serial_binding_conflict",
                            "serial binding does not match the active owner",
                        ),
                    )
                }
            }
            Route::OtaConfirm => {
                let Some(ota) = ota else {
                    return write_error(io, &ota_unavailable_error());
                };
                handle_ota_confirm(controller, ota, head, initial, io)
            }
            Route::BootJobCreate => handle_boot_job_create(controller, head, initial, io),
            Route::BootJobCancel { id } => match controller.cancel(id) {
                Ok(()) => {
                    io.write_response("204 No Content", b"")?;
                    Ok(SessionAction::None)
                }
                Err(error) => write_error(io, &error),
            },
            Route::BootJobStart { id } => handle_boot_job_start(controller, boot, head, id, io),
            Route::Unknown | Route::OtaImage | Route::BootJobUpload { .. } => write_error(
                io,
                &operation_error("not_found", "control endpoint does not exist"),
            ),
        },
    }
}

fn handle_ota_upload<E, IO: RequestIo>(
    controller: &mut BootController,
    ota: &mut dyn OtaBackend,
    request: &OtaUploadRequest,
    initial: &[u8],
    io: &mut IO,
) -> Result<SessionAction<E>, &'static str> {
    let result = {
        let serial = controller.serial_mut();
        ota.upload_image(request, initial, &mut |buf| io.read_chunk(buf, serial))
    };
    match result {
        Ok(()) => {
            let body = encode_json(&serde_json::json!({
                "update_id": core::str::from_utf8(&request.update_id).unwrap_or("")
            }));
            match body {
                Ok(bytes) => {
                    io.write_response("202 Accepted", &bytes)?;
                    Ok(SessionAction::Reset)
                }
                Err(error) => write_error(io, &error),
            }
        }
        Err(OtaUploadError::Device(error)) => write_error(io, &error),
        Err(OtaUploadError::Io(reason)) => Err(reason),
    }
}

fn handle_serial_continue<E, IO: RequestIo>(
    controller: &mut BootController,
    head: &RequestHead,
    initial: &[u8],
    io: &mut IO,
) -> Result<SessionAction<E>, &'static str> {
    let body = read_control_body(head.content_length, initial, controller.serial_mut(), io)?;
    let binding: SerialBinding = match serde_json::from_slice(&body) {
        Ok(binding) => binding,
        Err(_) => {
            return write_error(
                io,
                &operation_error("invalid_serial_binding", "serial binding JSON is invalid"),
            );
        }
    };
    if controller.serial_mut().grant(binding).is_ok() {
        write_json(io, "200 OK", controller.serial())
    } else {
        write_error(
            io,
            &operation_error(
                "serial_binding_conflict",
                "serial binding is already owned by another request",
            ),
        )
    }
}

fn handle_ota_confirm<E, IO: RequestIo>(
    controller: &mut BootController,
    ota: &mut dyn OtaBackend,
    head: &RequestHead,
    initial: &[u8],
    io: &mut IO,
) -> Result<SessionAction<E>, &'static str> {
    let body = read_control_body(head.content_length, initial, controller.serial_mut(), io)?;
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return write_error(
                io,
                &operation_error(
                    "invalid_ota_confirmation",
                    "OTA confirmation JSON is invalid",
                ),
            );
        }
    };
    let Some(update_id) = value
        .get("update_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return write_error(
            io,
            &operation_error(
                "invalid_ota_confirmation",
                "OTA confirmation requires a non-empty update_id",
            ),
        );
    };
    if parse_update_id(update_id).is_none() {
        return write_error(
            io,
            &operation_error("invalid_ota_confirmation", "OTA update_id is not a UUID"),
        );
    }
    let source = match head.ota_source() {
        Ok(source) => source,
        Err(message) => return write_error(io, &operation_error("invalid_ota_source", message)),
    };
    match ota.confirm(update_id, source) {
        Ok(()) => write_json(io, "200 OK", &ota.status_json()),
        Err(error) => write_error(io, &error),
    }
}

fn handle_boot_job_create<E, IO: RequestIo>(
    controller: &mut BootController,
    head: &RequestHead,
    initial: &[u8],
    io: &mut IO,
) -> Result<SessionAction<E>, &'static str> {
    let body = read_control_body(head.content_length, initial, controller.serial_mut(), io)?;
    let manifest: DeviceBootJob = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return write_error(
                io,
                &operation_error(
                    "invalid_boot_manifest",
                    "boot manifest JSON does not match the v7 schema",
                ),
            );
        }
    };
    let boot_id = manifest.boot_id.clone();
    let created = match controller.create(manifest) {
        Ok(created) => created,
        Err(error) => return write_error(io, &error),
    };
    let status = match controller.status_for(&boot_id) {
        Ok(status) => status,
        Err(error) => return write_error(io, &error),
    };
    write_json(io, if created { "201 Created" } else { "200 OK" }, &status)
}

fn handle_upload<E, IO: RequestIo>(
    controller: &mut BootController,
    id: &str,
    kind: FileKind,
    expected_size: usize,
    initial: &[u8],
    io: &mut IO,
) -> Result<SessionAction<E>, &'static str> {
    let name = file_label(kind);
    let data = {
        let mut source = IoBodySource {
            io,
            serial: controller.serial_mut(),
        };
        read_exact_body(expected_size, initial, Some(kind), &mut source)
    };
    let data = match data {
        Ok(data) => data,
        Err(error) => {
            return handle_upload_read_error(controller, id, name, expected_size, error, io);
        }
    };
    match controller.upload(id, kind, data) {
        Ok(()) => {
            io.report_progress(controller.serial_mut(), &format!("{name} verified"));
            match controller.status_for(id) {
                Ok(status) => write_json(io, "200 OK", &status),
                Err(error) => write_error(io, &error),
            }
        }
        Err(error) => {
            io.report_progress(
                controller.serial_mut(),
                &format!("{name} verification failed"),
            );
            write_error(io, &error)
        }
    }
}

fn handle_upload_read_error<E, IO: RequestIo>(
    controller: &mut BootController,
    id: &str,
    name: &str,
    expected_size: usize,
    error: BodyReadError,
    io: &mut IO,
) -> Result<SessionAction<E>, &'static str> {
    io.report_progress(
        controller.serial_mut(),
        &format!("receiving {name} failed ({error:?})"),
    );
    match error {
        BodyReadError::UnexpectedEof => {
            let device_error = operation_error(
                "image_size_mismatch",
                format!("upload ended before declared length {expected_size}"),
            );
            let _ = controller.fail(id, device_error.clone());
            write_error(io, &device_error)
        }
        BodyReadError::Overflow => {
            let device_error = operation_error(
                "image_size_mismatch",
                format!("upload exceeded declared length {expected_size}"),
            );
            let _ = controller.fail(id, device_error.clone());
            write_error(io, &device_error)
        }
        BodyReadError::OutOfMemory => {
            let device_error = operation_error(
                "image_load_failed",
                "insufficient resources while receiving image upload",
            );
            let _ = controller.fail(id, device_error.clone());
            write_error(io, &device_error)
        }
        BodyReadError::Io(reason) => {
            let _ = controller.fail(
                id,
                operation_error(
                    "image_receive_failed",
                    format!("failed to receive complete upload: {reason}"),
                ),
            );
            Err(reason)
        }
    }
}

fn handle_boot_job_start<B: BootBackend, IO: RequestIo>(
    controller: &mut BootController,
    boot: &mut B,
    head: &RequestHead,
    id: &str,
    io: &mut IO,
) -> Result<SessionAction<B::Execution>, &'static str> {
    io.report_progress(controller.serial_mut(), "preparing kernel handoff");
    let execution = match controller.prepare(id, head.header("x-serial-binding"), boot) {
        Ok(execution) => execution,
        Err(error) => return write_error(io, &error),
    };
    let injected_error: Option<fn() -> &'static str> = if qemu_202_write_failure(id) {
        Some(|| "injected 202 response write failure")
    } else {
        None
    };
    let execution = commit_after_successful_write_with(
        || io.write_response("202 Accepted", br#"{"phase":"ready_to_handoff"}"#),
        execution,
        B::cancel_execution,
        injected_error,
    )?;
    Ok(SessionAction::Boot { execution })
}
