//! Device-owned, volatile HTTP boot transaction.

extern crate alloc;

use alloc::{format, rc::Rc, string::String};
use core::cell::RefCell;

pub use axloader::boot_job::FileKind;
use axloader::boot_job::{BootJob, BootJobStore, operation_error};
use httpboot_protocol::{
    DeviceBootStatus, DeviceOperationError, LoaderHardwareInfo, MAX_HTTP_BOOT_INITRAMFS_BYTES,
    MacAddress,
};

use super::{elf_loader, execution::BootExecution};

#[cfg(target_arch = "riscv64")]
pub(super) struct Trees {
    // Drop the replacement before the tree to which it points.
    uploaded: Option<super::fdt::Fdt>,
    base: super::fdt::Fdt,
}

#[cfg(target_arch = "riscv64")]
impl Trees {
    fn restore_base(&mut self) -> Result<(), DeviceOperationError> {
        if let Some(tree) = &mut self.uploaded {
            tree.restore().map_err(|e| {
                operation_error(
                    "dtb_restore_failed",
                    format!("cannot restore original DTB: {e:?}"),
                )
            })?;
            self.uploaded = None;
        }
        Ok(())
    }
}

pub struct BootServer {
    #[cfg(target_arch = "riscv64")]
    trees: Trees,
    epoch: String,
    mac_address: MacAddress,
    current_mac_address: MacAddress,
    hardware: LoaderHardwareInfo,
    jobs: BootJobStore,
    pub serial: Rc<RefCell<httpboot_protocol::LoaderSerialStatus>>,
}

impl BootServer {
    pub fn new(
        epoch: String,
        mac_address: MacAddress,
        current_mac_address: MacAddress,
        hardware: LoaderHardwareInfo,
        serial: Rc<RefCell<httpboot_protocol::LoaderSerialStatus>>,
        #[cfg(target_arch = "riscv64")] base: super::fdt::Fdt,
    ) -> Self {
        Self {
            epoch,
            mac_address,
            current_mac_address,
            hardware,
            #[cfg(target_arch = "riscv64")]
            trees: Trees {
                base,
                uploaded: None,
            },
            jobs: BootJobStore::default(),
            serial,
        }
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn busy(&self) -> bool {
        self.jobs.busy()
    }

    pub fn mac_address(&self) -> MacAddress {
        self.mac_address
    }

    pub fn current_mac_address(&self) -> MacAddress {
        self.current_mac_address
    }

    pub fn hardware(&self) -> &LoaderHardwareInfo {
        &self.hardware
    }

    pub fn status(&self) -> Option<DeviceBootStatus> {
        self.jobs.status()
    }

    pub fn status_for(&self, id: &str) -> Result<DeviceBootStatus, DeviceOperationError> {
        self.jobs.status_for(id)
    }

    pub fn failure(&self, id: &str) -> Result<Option<&DeviceOperationError>, DeviceOperationError> {
        self.jobs.failure(id)
    }

    pub fn create(&mut self, body: &[u8]) -> Result<bool, DeviceOperationError> {
        let limit = MAX_HTTP_BOOT_INITRAMFS_BYTES;
        #[cfg(target_arch = "riscv64")]
        {
            self.jobs.create_with_optional_dtb(body, limit, limit)
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            let manifest = serde_json::from_slice(body).map_err(|_| {
                operation_error(
                    "invalid_boot_manifest",
                    "boot manifest JSON does not match the v7 schema",
                )
            })?;
            self.jobs.create(manifest, limit, limit)
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub(super) fn into_trees(self) -> Trees {
        self.trees
    }

    #[cfg(target_arch = "riscv64")]
    pub fn dtb_descriptor(
        &self,
        id: &str,
    ) -> Result<&httpboot_protocol::DeviceBootImage, DeviceOperationError> {
        self.jobs.job(id)?.dtb().ok_or_else(|| {
            operation_error("dtb_not_requested", "boot manifest does not request a DTB")
        })
    }

    #[cfg(target_arch = "riscv64")]
    pub fn receive_dtb(
        &mut self,
        id: &str,
        read: impl FnOnce(&mut [u8]) -> uefi::Result<()>,
    ) -> Result<(), DeviceOperationError> {
        let descriptor = self.dtb_descriptor(id)?;
        let digest =
            axloader::integrity::decode_sha256(&descriptor.sha256).expect("validated DTB digest");
        match self.trees.base.receive(
            descriptor.size as usize,
            digest,
            self.trees.uploaded.is_some(),
            read,
        ) {
            Ok(Some(tree)) => self.trees.uploaded = Some(tree),
            Ok(None) => {}
            Err(error) => {
                let code = match error.status() {
                    uefi::Status::CRC_ERROR => "image_digest_mismatch",
                    uefi::Status::END_OF_FILE => "image_size_mismatch",
                    _ => "dtb_prepare_failed",
                };
                let error = operation_error(code, format!("DTB upload failed: {error:?}"));
                self.fail(id, error.clone())?;
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn descriptor(
        &self,
        id: &str,
        kind: FileKind,
    ) -> Result<&httpboot_protocol::DeviceBootImage, DeviceOperationError> {
        #[cfg(target_arch = "riscv64")]
        if self.jobs.job(id)?.dtb().is_some() && self.trees.uploaded.is_none() {
            return Err(operation_error(
                "dtb_not_uploaded",
                "install the declared DTB before other images",
            ));
        }
        self.jobs.descriptor(id, kind)
    }

    pub fn upload(
        &mut self,
        id: &str,
        kind: FileKind,
        data: alloc::vec::Vec<u8>,
    ) -> Result<(), DeviceOperationError> {
        let result = self.jobs.upload(id, kind, data);
        #[cfg(target_arch = "riscv64")]
        if result.is_err() && matches!(self.jobs.failure(id), Ok(Some(_))) {
            self.trees.restore_base()?;
        }
        result
    }

    pub fn cancel(&mut self, id: &str) -> Result<(), DeviceOperationError> {
        #[cfg(target_arch = "riscv64")]
        {
            self.jobs.failure(id)?;
            self.trees.restore_base()?;
        }
        self.jobs.cancel(id)
    }

    pub fn fail(
        &mut self,
        id: &str,
        error: DeviceOperationError,
    ) -> Result<(), DeviceOperationError> {
        self.jobs.fail(id, error)?;
        #[cfg(target_arch = "riscv64")]
        self.trees.restore_base()?;
        Ok(())
    }

    pub fn prepare(
        &mut self,
        id: &str,
        binding: Option<&str>,
    ) -> Result<BootExecution, DeviceOperationError> {
        let job = self.jobs.job(id)?;
        if !binding.is_some_and(|binding| self.serial.borrow().permits_start(binding)) {
            return Err(operation_error(
                "serial_binding_required",
                "a valid X-Serial-Binding header is required before start",
            ));
        }
        if job.kernel().is_none() {
            return Err(operation_error(
                "kernel_not_uploaded",
                "kernel upload is not complete",
            ));
        }
        if job.manifest().initramfs.is_some() && job.initramfs().is_none() {
            return Err(operation_error(
                "initramfs_not_uploaded",
                "initramfs upload is not complete",
            ));
        }
        let prepared = load_execution(job);
        if let Err(error) = &prepared {
            self.fail(id, error.clone())?;
        }
        prepared
    }
}

fn load_execution(job: &BootJob) -> Result<BootExecution, DeviceOperationError> {
    let bytes = job.kernel().expect("prepare checked kernel presence");
    let elf = elf_loader::load_elf(bytes).map_err(|error| error.device_error())?;
    BootExecution::prepare(elf, job.manifest().cmdline.as_deref(), job.initramfs()).map_err(
        |error| {
            operation_error(
                "handoff_prepare_failed",
                format!("EFI handoff preparation failed: {error}"),
            )
        },
    )
}
