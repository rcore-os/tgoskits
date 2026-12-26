//! EFI registration and rollback for the Linux initramfs provider.
use alloc::{boxed::Box, vec::Vec};
use core::{ffi::c_void, mem};

use uefi::{Status, boot};
use uefi_raw::protocol::{device_path::DevicePathProtocol, media::LoadFile2Protocol};

use super::initrd::InitrdProvider;

/// Owns the interfaces for a Linux EFI initramfs provider.
#[must_use]
pub struct InitrdPublication {
    provider: Box<InitrdProvider>,
    device_path: Option<uefi::Handle>,
    load_file_installed: bool,
}

impl InitrdPublication {
    /// Copies an initramfs into storage that can outlive the registration call.
    pub fn new(source: &[u8]) -> Result<Self, Status> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(source.len())
            .map_err(|_| Status::OUT_OF_RESOURCES)?;
        bytes.extend_from_slice(source);
        Ok(Self {
            provider: Box::new(InitrdProvider::new(bytes.into_boxed_slice())),
            device_path: None,
            load_file_installed: false,
        })
    }

    /// Registers the device path and LoadFile2 interfaces on the same handle.
    ///
    /// # Safety
    /// Call at most once on this object while Boot Services are active. Even on
    /// error, revoke the registration before dropping the object. If Boot Services
    /// have exited, retain the object and its allocations instead.
    pub unsafe fn publish(&mut self) -> Result<(), Status> {
        let device_path = (&raw const self.provider.device_path).cast::<c_void>();
        // SAFETY: the boxed provider retains both interfaces through rollback.
        let handle = unsafe {
            boot::install_protocol_interface(None, &DevicePathProtocol::GUID, device_path)
        }
        .map_err(|error| error.status())?;
        self.device_path = Some(handle);
        let protocol = (&raw mut self.provider.protocol).cast::<c_void>();
        // SAFETY: this protocol is backed by the same exclusively owned provider.
        unsafe {
            boot::install_protocol_interface(Some(handle), &LoadFile2Protocol::GUID, protocol)
        }
        .map_err(|error| error.status())?;
        self.load_file_installed = true;
        Ok(())
    }

    /// Unregisters the interfaces while Boot Services remain active.
    pub fn revoke(mut self) -> Result<(), Status> {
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
            .map_err(|error| error.status());
        }
        let device_path = (&raw const self.provider.device_path).cast::<c_void>();
        // SAFETY: this is the original path installed on the same handle.
        let path_result = unsafe {
            boot::uninstall_protocol_interface(handle, &DevicePathProtocol::GUID, device_path)
        }
        .map_err(|error| error.status());
        let result = result.and(path_result);
        if result.is_err() {
            mem::forget(self.provider);
        }
        result
    }
}
