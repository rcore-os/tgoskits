//! Volatile control-plane state for one loader instance.

use alloc::{string::String, vec::Vec};

use httpboot_protocol::{
    BootCapabilities, DEVICE_PROTOCOL_VERSION, DeviceBootImage, DeviceBootJob, DeviceBootStatus,
    DeviceOperationError, LoaderDeviceStatus, LoaderHardwareInfo, LoaderSerialStatus, MacAddress,
};

use super::{BootBackend, OtaBackend};
use crate::boot_job::{BootJobStore, FileKind, operation_error};

/// Static identity and size limits used to construct a [`BootController`].
pub struct ControllerConfig {
    /// Current boot epoch published in announcements and required on mutations.
    pub epoch: String,
    /// Permanent or primary interface MAC address.
    pub mac_address: MacAddress,
    /// Active interface MAC address.
    pub current_mac_address: MacAddress,
    /// Non-empty architecture string reported by v7 status responses.
    pub arch_name: &'static str,
    /// Crate/loader version string reported by v7 status responses.
    pub loader_version: &'static str,
    /// Optional SMBIOS/hardware identification metadata.
    pub hardware: LoaderHardwareInfo,
    /// Maximum kernel upload size accepted by `BootJobStore`.
    pub max_kernel_bytes: usize,
    /// Maximum initramfs upload size accepted by `BootJobStore`.
    pub max_initramfs_bytes: usize,
    /// Initial serial console identification and binding status.
    pub serial: LoaderSerialStatus,
}

/// Shared state for one loader control-plane instance.
pub struct BootController {
    epoch: String,
    mac_address: MacAddress,
    current_mac_address: MacAddress,
    arch_name: &'static str,
    loader_version: &'static str,
    hardware: LoaderHardwareInfo,
    max_kernel_bytes: usize,
    max_initramfs_bytes: usize,
    boot_capabilities: BootCapabilities,
    jobs: BootJobStore,
    serial: LoaderSerialStatus,
}

impl BootController {
    /// Creates a new controller with an empty boot job slot.
    pub fn new(config: ControllerConfig) -> Self {
        let boot_capabilities = default_boot_capabilities(config.max_kernel_bytes);
        Self {
            epoch: config.epoch,
            mac_address: config.mac_address,
            current_mac_address: config.current_mac_address,
            arch_name: config.arch_name,
            loader_version: config.loader_version,
            hardware: config.hardware,
            max_kernel_bytes: config.max_kernel_bytes,
            max_initramfs_bytes: config.max_initramfs_bytes,
            boot_capabilities,
            jobs: BootJobStore::default(),
            serial: config.serial,
        }
    }

    /// Returns the current boot epoch.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Returns the primary interface MAC address.
    pub fn mac_address(&self) -> MacAddress {
        self.mac_address
    }

    /// Returns the active interface MAC address.
    pub fn current_mac_address(&self) -> MacAddress {
        self.current_mac_address
    }

    /// Returns whether a boot job currently owns the volatile slot.
    pub fn busy(&self) -> bool {
        self.jobs.busy()
    }

    /// Returns the protocol status of the current boot job, if any.
    pub fn status(&self) -> Option<DeviceBootStatus> {
        self.jobs.status()
    }

    /// Returns the protocol status for `id`, including terminal failures.
    pub fn status_for(&self, id: &str) -> Result<DeviceBootStatus, DeviceOperationError> {
        self.jobs.status_for(id)
    }

    /// Returns the current serial status snapshot.
    pub fn serial(&self) -> &LoaderSerialStatus {
        &self.serial
    }

    /// Returns mutable access to serial status for platform beacons.
    pub fn serial_mut(&mut self) -> &mut LoaderSerialStatus {
        &mut self.serial
    }

    /// Returns whether the active serial console is ready for bound grants.
    pub fn serial_ready(&self) -> bool {
        self.serial.ready
    }

    /// Returns the serial ID when an unbound ready console should emit a beacon.
    pub fn serial_beacon_id(&self) -> Option<&str> {
        super::beacon_serial_id(&self.serial, false)
    }

    /// Returns the recorded terminal failure for `id`, if any.
    pub fn failure(&self, id: &str) -> Result<Option<&DeviceOperationError>, DeviceOperationError> {
        self.jobs.failure(id)
    }

    /// Creates a new boot job or accepts an idempotent retry.
    pub fn create(&mut self, manifest: DeviceBootJob) -> Result<bool, DeviceOperationError> {
        if manifest.dtb.is_some() && !self.boot_capabilities.dtb {
            return Err(operation_error(
                "dtb_unsupported",
                "this loader target does not support custom DTB handoff",
            ));
        }
        self.jobs
            .create(manifest, self.max_kernel_bytes, self.max_initramfs_bytes)
    }

    /// Returns the descriptor for one file in boot job `id`.
    pub fn descriptor(
        &self,
        id: &str,
        kind: FileKind,
    ) -> Result<&DeviceBootImage, DeviceOperationError> {
        self.jobs.descriptor(id, kind)
    }

    /// Stores and verifies a complete uploaded file for boot job `id`.
    pub fn upload(
        &mut self,
        id: &str,
        kind: FileKind,
        data: Vec<u8>,
    ) -> Result<(), DeviceOperationError> {
        self.jobs.upload(id, kind, data)
    }

    /// Cancels boot job `id`.
    pub fn cancel(&mut self, id: &str) -> Result<(), DeviceOperationError> {
        self.jobs.cancel(id)
    }

    /// Records the first terminal failure for boot job `id`.
    pub fn fail(
        &mut self,
        id: &str,
        error: DeviceOperationError,
    ) -> Result<(), DeviceOperationError> {
        self.jobs.fail(id, error)
    }

    /// Whether the backend owns a published tree for the current job.
    pub fn has_published_dtb(&self) -> bool {
        self.jobs.has_published_dtb()
    }

    pub(super) fn mark_dtb_published(&mut self) {
        self.jobs.mark_dtb_published();
    }

    /// Validates start preconditions and delegates target preparation to `backend`.
    pub fn prepare<B: BootBackend>(
        &mut self,
        id: &str,
        binding: Option<&str>,
        backend: &mut B,
    ) -> Result<B::Execution, DeviceOperationError> {
        let job = self.jobs.job(id)?;
        if !binding.is_some_and(|value| self.serial.permits_start(value)) {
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
        if job.expects_dtb() {
            return Err(operation_error(
                "dtb_not_uploaded",
                "DTB upload is not complete",
            ));
        }
        let prepared = backend.prepare(job);
        if let Err(error) = &prepared {
            self.jobs.fail(id, error.clone())?;
        }
        prepared
    }

    pub(super) fn max_initramfs_bytes(&self) -> usize {
        self.max_initramfs_bytes
    }

    #[cfg(test)]
    pub(super) fn set_boot_capabilities(&mut self, capabilities: BootCapabilities) {
        self.boot_capabilities = capabilities;
    }

    pub(super) fn device_status(&self, ota: Option<&dyn OtaBackend>) -> LoaderDeviceStatus {
        LoaderDeviceStatus {
            protocol_version: DEVICE_PROTOCOL_VERSION,
            boot_epoch: self.epoch.clone(),
            mac_address: self.mac_address,
            current_mac_address: self.current_mac_address,
            arch: self.arch_name.into(),
            loader_version: self.loader_version.into(),
            hardware: self.hardware.clone(),
            boot: self.jobs.status(),
            ota: ota.map(OtaBackend::protocol_state),
            serial: Some(self.serial.clone()),
            boot_capabilities: Some(self.boot_capabilities.clone()),
        }
    }
}

fn default_boot_capabilities(max_kernel_bytes: usize) -> BootCapabilities {
    BootCapabilities {
        dtb: cfg!(any(axloader_arceos_direct, target_os = "uefi")),
        max_kernel_bytes: max_kernel_bytes as u64,
        entry_el: if cfg!(axloader_arceos_direct) {
            Some(if cfg!(feature = "direct-el2") { 2 } else { 1 })
        } else {
            None
        },
    }
}
