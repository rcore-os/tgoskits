//! EFI registration and rollback for the Linux initramfs provider.
use alloc::{boxed::Box, vec::Vec};
use core::{ffi::c_void, mem};

use uefi::boot;
use uefi_raw::protocol::{device_path::DevicePathProtocol, media::LoadFile2Protocol};

use crate::handoff::{HandoffError, uefi_protocol::initrd::InitrdProvider};

pub(super) struct PublishedPayload {
    provider: Box<InitrdProvider>,
    device_path: Option<uefi::Handle>,
    load_file_installed: bool,
}

pub(super) fn prepare_uploaded(
    initramfs: Option<&[u8]>,
) -> Result<Option<PublishedPayload>, HandoffError> {
    let Some(source) = initramfs else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(source.len())
        .map_err(|_| HandoffError::Firmware(uefi::Status::OUT_OF_RESOURCES.0))?;
    bytes.extend_from_slice(source);
    Ok(Some(PublishedPayload {
        provider: Box::new(InitrdProvider::new(bytes.into_boxed_slice())),
        device_path: None,
        load_file_installed: false,
    }))
}

impl PublishedPayload {
    pub(super) fn publish(&mut self) -> Result<(), HandoffError> {
        let device_path = (&raw const self.provider.device_path).cast::<c_void>();
        // SAFETY: the boxed provider retains both interfaces through rollback.
        let handle = unsafe {
            boot::install_protocol_interface(None, &DevicePathProtocol::GUID, device_path)
        }
        .map_err(|error| HandoffError::Firmware(error.status().0))?;
        self.device_path = Some(handle);
        let protocol = (&raw mut self.provider.protocol).cast::<c_void>();
        // SAFETY: this protocol is backed by the same exclusively owned provider.
        unsafe {
            boot::install_protocol_interface(Some(handle), &LoadFile2Protocol::GUID, protocol)
        }
        .map_err(|error| HandoffError::Firmware(error.status().0))?;
        self.load_file_installed = true;
        Ok(())
    }

    pub(super) fn revoke(mut self) -> Result<(), HandoffError> {
        let Some(handle) = self.device_path else {
            return Ok(());
        };
        let mut result = Ok(());
        if self.load_file_installed {
            let protocol = (&raw mut self.provider.protocol).cast::<c_void>();
            // SAFETY: this pointer is the installed interface on this handle.
            result = unsafe {
                boot::uninstall_protocol_interface(handle, &LoadFile2Protocol::GUID, protocol)
            }
            .map_err(|error| HandoffError::RollbackFailed(error.status().0));
        }
        let device_path = (&raw const self.provider.device_path).cast::<c_void>();
        // SAFETY: this is the original path installed on the same handle.
        let path_result = unsafe {
            boot::uninstall_protocol_interface(handle, &DevicePathProtocol::GUID, device_path)
        }
        .map_err(|error| HandoffError::RollbackFailed(error.status().0));
        let result = result.and(path_result);
        if result.is_err() {
            mem::forget(self.provider);
        }
        result
    }
}
