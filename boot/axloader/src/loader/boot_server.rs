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
pub(super) struct UefiBackend {
    #[cfg(target_arch = "riscv64")]
    pub(super) uploaded: Option<super::fdt::Fdt>,
    #[cfg(target_arch = "riscv64")]
    pub(super) base: super::fdt::Fdt,
}

#[cfg(target_arch = "riscv64")]
impl UefiBackend {
    pub(super) fn restore(&mut self) {
        if let Some(mut tree) = self.uploaded.take()
            && let Err(error) = tree.restore()
        {
            super::reset_failed_handoff(error.status().0);
        }
    }
}

impl BootBackend for UefiBackend {
    type Execution = BootExecution;

    #[cfg(target_arch = "riscv64")]
    fn requires_dtb_first(&self) -> bool {
        true
    }

    #[cfg(target_arch = "riscv64")]
    fn receive_dtb(
        &mut self,
        image: &httpboot_protocol::DeviceBootImage,
        read: &mut dyn FnMut(&mut [u8]) -> Result<(), axloader::http_session::BodyReadError>,
    ) -> Option<Result<(), DeviceOperationError>> {
        let digest =
            axloader::integrity::decode_sha256(&image.sha256).expect("validated DTB digest");
        Some(
            self.base
                .receive(
                    image.size as usize,
                    digest,
                    self.uploaded.is_some(),
                    |bytes| read(bytes).map_err(|_| uefi::Status::ABORTED.into()),
                )
                .map(|tree| {
                    if tree.is_some() {
                        self.uploaded = tree;
                    }
                })
                .map_err(|error| {
                    let code = match error.status() {
                        uefi::Status::CRC_ERROR => "image_digest_mismatch",
                        _ => "dtb_prepare_failed",
                    };
                    operation_error(code, format!("DTB upload failed: {error:?}"))
                }),
        )
    }

    fn prepare(&mut self, job: &BootJob) -> Result<Self::Execution, DeviceOperationError> {
        #[cfg(target_arch = "riscv64")]
        if self.uploaded.is_none() && !self.base.bootable {
            return Err(operation_error(
                "dtb_prepare_failed",
                "firmware reservations exceed kernel capacity; supply a replacement DTB",
            ));
        }
        let bytes = job.kernel().expect("prepare checked kernel presence");
        let elf = elf_loader::load_elf(bytes).map_err(|error| error.device_error())?;
        let execution = BootExecution::prepare(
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
        })?;
        #[cfg(target_arch = "riscv64")]
        if let Err(error) = self
            .uploaded
            .as_ref()
            .unwrap_or(&self.base)
            .check_handoff(execution.image)
        {
            execution.cancel();
            return Err(operation_error(
                "dtb_prepare_failed",
                format!("DTB handoff layout rejected: {error:?}"),
            ));
        }
        Ok(execution)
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
