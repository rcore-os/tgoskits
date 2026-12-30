//! UEFI target adapter for the shared HTTP boot control-plane core.

extern crate alloc;

use alloc::{format, string::String};

use axloader::{
    boot_job::{BootJob, operation_error},
    http_session::{BootBackend, BootController, ControllerConfig},
    target::CURRENT,
};
use httpboot_protocol::{
    DeviceOperationError, LoaderHardwareInfo, LoaderSerialStatus, MAX_HTTP_BOOT_INITRAMFS_BYTES,
    MacAddress,
};

use super::{elf_loader, execution::BootExecution};

/// UEFI backend supplying ELF loading and explicit post-202 cancellation.
pub(super) struct UefiBackend;

impl BootBackend for UefiBackend {
    type Execution = BootExecution;

    fn prepare(&mut self, job: &BootJob) -> Result<Self::Execution, DeviceOperationError> {
        let bytes = job.kernel().expect("prepare checked kernel presence");
        let elf = elf_loader::load_elf(bytes).map_err(|error| error.device_error())?;
        BootExecution::prepare(
            elf,
            job.manifest().cmdline.as_deref(),
            job.initramfs(),
            job.dtb(),
        )
        .map_err(|error| {
            operation_error(
                "handoff_prepare_failed",
                format!("EFI handoff preparation failed: {error}"),
            )
        })
    }

    fn cancel_execution(execution: Self::Execution) {
        execution.cancel();
    }
}

pub(super) fn new_controller(
    epoch: String,
    mac_address: MacAddress,
    current_mac_address: MacAddress,
    hardware: LoaderHardwareInfo,
    serial: LoaderSerialStatus,
) -> BootController {
    BootController::new(ControllerConfig {
        epoch,
        mac_address,
        current_mac_address,
        arch_name: CURRENT.arch_name,
        loader_version: env!("CARGO_PKG_VERSION"),
        hardware,
        max_kernel_bytes: MAX_HTTP_BOOT_INITRAMFS_BYTES,
        max_initramfs_bytes: MAX_HTTP_BOOT_INITRAMFS_BYTES,
        serial,
    })
}
