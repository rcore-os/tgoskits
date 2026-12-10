//! Boot Services calls for the firmware context owned by the boot CPU.

use core::{
    ops::{Deref, DerefMut},
    ptr::{self, NonNull},
};

use uefi::{
    Handle, Result, Status, StatusExt,
    boot::{AllocateType, MemoryType, OpenProtocolAttributes},
    proto::{
        ProtocolPointer, device_path::DevicePath, loaded_image::LoadedImage,
        media::fs::SimpleFileSystem,
    },
};
use uefi_raw::table::{
    boot::{AllocateType as RawAllocateType, BootServices},
    system::SystemTable,
};

/// Exclusive firmware entry context owned by the boot CPU.
pub(crate) struct FirmwareBootContext {
    system: NonNull<SystemTable>,
    image: Handle,
}

pub(super) struct FirmwareRuntimeContext {
    pub(super) system: NonNull<SystemTable>,
    pub(super) memory_map: super::ExitBootMemoryMap,
}

impl FirmwareBootContext {
    /// # Safety
    /// Call once in the owning EFI entry while boot services and their mapping
    /// are live. No other context may use services or exit them concurrently.
    pub(super) unsafe fn new(system: NonNull<SystemTable>, image: Handle) -> Self {
        Self { system, image }
    }

    fn services_ptr(&self) -> Result<NonNull<BootServices>> {
        // SAFETY: the entry owns the live system table until exit.
        NonNull::new(unsafe { self.system.as_ref().boot_services })
            .ok_or_else(|| Status::UNSUPPORTED.into())
    }

    fn services(&self) -> Result<&BootServices> {
        // SAFETY: the shared context borrow keeps boot services live.
        Ok(unsafe { self.services_ptr()?.as_ref() })
    }

    pub(crate) fn image_handle(&self) -> Handle {
        self.image
    }

    pub(super) fn exit_boot_services(self) -> FirmwareRuntimeContext {
        super::retire_firmware_output();
        let system = self.system;
        let services = self.services_ptr().unwrap_or_else(|error| {
            super::reset_on_exit_boot_services_failure(system, error.status())
        });
        // SAFETY: consuming the only context requires all protocol borrows
        // to end, and the firmware console is already retired.
        let memory_map =
            unsafe { super::exit_boot_services_no_alloc(system, services, self.image) };
        FirmwareRuntimeContext { system, memory_map }
    }

    pub(crate) fn allocate_pages(
        &self,
        kind: AllocateType,
        ty: MemoryType,
        count: usize,
    ) -> Result<NonNull<u8>> {
        let services = self.services()?;
        let (kind, initial_address) = match kind {
            AllocateType::AnyPages => (RawAllocateType::ANY_PAGES, 0),
            AllocateType::MaxAddress(address) => (RawAllocateType::MAX_ADDRESS, address),
            AllocateType::Address(address) => (RawAllocateType::ADDRESS, address),
        };
        let mut address = initial_address;
        // SAFETY: the live firmware owns the allocator and writes the address to a local slot.
        unsafe { (services.allocate_pages)(kind, ty, count, &mut address) }.to_result()?;
        if let Some(pointer) = NonNull::new(address as *mut u8) {
            return Ok(pointer);
        }

        // Keep page zero reserved during the retry so firmware can choose a nonnull address.
        address = initial_address;
        // SAFETY: the first allocation is still ours. The retry has a separate output slot.
        let retry = unsafe { (services.allocate_pages)(kind, ty, count, &mut address) }.to_result();
        // SAFETY: we never publish the allocation at physical address zero.
        let _ = unsafe { (services.free_pages)(0, count) };
        retry?;
        NonNull::new(address as *mut u8).ok_or_else(|| Status::OUT_OF_RESOURCES.into())
    }

    /// # Safety
    /// The caller must uniquely own all the specified firmware pages and stop using them.
    pub(crate) unsafe fn free_pages(&self, address: NonNull<u8>, count: usize) -> Result {
        let services = self.services()?;
        // SAFETY: the caller relinquishes these pages to the live firmware allocator.
        unsafe { (services.free_pages)(address.as_ptr() as u64, count) }.to_result()
    }

    #[cfg(all(target_arch = "loongarch64", feature = "efi-handoff"))]
    pub(super) fn allocate_pool(&self, ty: MemoryType, size: usize) -> Result<NonNull<u8>> {
        let services = self.services()?;
        let mut address = ptr::null_mut();
        // SAFETY: the live firmware owns the allocator and writes to a local pointer slot.
        unsafe { (services.allocate_pool)(ty, size, &mut address) }.to_result()?;
        NonNull::new(address).ok_or_else(|| Status::OUT_OF_RESOURCES.into())
    }

    /// # Safety
    /// The pointer must own an unpublished pool allocation from this Boot Services instance.
    #[cfg(all(target_arch = "loongarch64", feature = "efi-handoff"))]
    pub(super) unsafe fn free_pool(&self, address: NonNull<u8>) -> Result {
        let services = self.services()?;
        // SAFETY: the caller relinquishes this allocation to the live firmware allocator.
        unsafe { (services.free_pool)(address.as_ptr()) }.to_result()
    }

    /// # Safety
    /// The installed table must stay valid as long as firmware can expose its GUID.
    #[cfg(all(target_arch = "loongarch64", feature = "efi-handoff"))]
    pub(super) unsafe fn install_configuration_table(
        &self,
        guid: &uefi::Guid,
        address: *const core::ffi::c_void,
    ) -> Result {
        let services = self.services()?;
        // SAFETY: the caller retains the table storage after publication.
        unsafe { (services.install_configuration_table)(guid, address) }.to_result()
    }

    pub(super) fn get_handle_for_protocol<P: ProtocolPointer + ?Sized>(&self) -> Result<Handle> {
        const BY_PROTOCOL: i32 = 2;
        let services = self.services()?;
        let mut count = 0;
        let mut buffer = ptr::null_mut();
        // SAFETY: firmware writes the handle count and its owned pool pointer into local slots.
        unsafe {
            (services.locate_handle_buffer)(
                BY_PROTOCOL,
                &P::GUID,
                ptr::null(),
                &mut count,
                &mut buffer,
            )
        }
        .to_result()?;
        let handle = if count != 0 && !buffer.is_null() {
            // SAFETY: the successful request returned at least one firmware handle.
            unsafe { Handle::from_ptr(buffer.read()) }
        } else {
            None
        };
        if !buffer.is_null() {
            // SAFETY: the first handle is copied out and no reference into the owned buffer survives.
            unsafe { (services.free_pool)(buffer.cast()) }.to_result()?;
        }
        handle.ok_or_else(|| Status::NOT_FOUND.into())
    }

    pub(super) fn locate_device_path<P: ProtocolPointer + ?Sized>(
        &self,
        path: &mut &DevicePath,
    ) -> Result<Handle> {
        let services = self.services()?;
        let mut address = path.as_ffi_ptr().cast();
        let mut handle = ptr::null_mut();
        // SAFETY: the input is a valid device path. The service advances the local
        // pointer within it and writes a handle to a separate local slot.
        unsafe { (services.locate_device_path)(&P::GUID, &mut address, &mut handle) }
            .to_result()?;
        // SAFETY: the returned pointer borrows the unconsumed part of the original device path.
        *path = unsafe { DevicePath::from_ffi_ptr(address.cast()) };
        // SAFETY: the service returned a firmware handle for the resolved path.
        unsafe { Handle::from_ptr(handle) }.ok_or_else(|| Status::NOT_FOUND.into())
    }

    pub(crate) fn open_protocol_exclusive<P: ProtocolPointer + ?Sized>(
        &self,
        handle: Handle,
    ) -> Result<Protocol<'_, P>> {
        let services = self.services()?;
        let image = self.image_handle();
        let mut interface = ptr::null_mut();
        // SAFETY: the current image is the agent, and an exclusive open pins the
        // interface until CloseProtocol uses the same handle, GUID and agent.
        unsafe {
            (services.open_protocol)(
                handle.as_ptr(),
                &P::GUID,
                &mut interface,
                image.as_ptr(),
                ptr::null_mut(),
                OpenProtocolAttributes::Exclusive as u32,
            )
        }
        .to_result()?;
        if interface.is_null() {
            // SAFETY: close the successful open even if firmware returned no interface.
            unsafe {
                (services.close_protocol)(
                    handle.as_ptr(),
                    &P::GUID,
                    image.as_ptr(),
                    ptr::null_mut(),
                )
            }
            .to_result()?;
            return Err(Status::UNSUPPORTED.into());
        }
        // SAFETY: the exclusive protocol open returned an interface for P's GUID.
        let interface = unsafe { P::mut_ptr_from_ffi(interface) };
        Ok(Protocol {
            services,
            handle,
            image,
            interface,
        })
    }

    pub(crate) fn get_image_file_system(
        &self,
        handle: Handle,
    ) -> Result<Protocol<'_, SimpleFileSystem>> {
        let image = self.open_protocol_exclusive::<LoadedImage>(handle)?;
        let device = image.device().ok_or(Status::UNSUPPORTED)?;
        let path = self.open_protocol_exclusive::<DevicePath>(device)?;
        self.open_protocol_exclusive(self.locate_device_path::<SimpleFileSystem>(&mut &*path)?)
    }
}

/// An exclusively opened protocol. Boot callers drop it before exiting services.
pub(crate) struct Protocol<'boot, P: ProtocolPointer + ?Sized> {
    services: &'boot BootServices,
    handle: Handle,
    image: Handle,
    interface: *mut P,
}

impl<P: ProtocolPointer + ?Sized> Deref for Protocol<'_, P> {
    type Target = P;

    fn deref(&self) -> &P {
        // SAFETY: this guard retains the successful exclusive open for the borrow.
        unsafe { &*self.interface }
    }
}

impl<P: ProtocolPointer + ?Sized> DerefMut for Protocol<'_, P> {
    fn deref_mut(&mut self) -> &mut P {
        // SAFETY: the open is exclusive and this guard is uniquely borrowed.
        unsafe { &mut *self.interface }
    }
}

impl<P: ProtocolPointer + ?Sized> Drop for Protocol<'_, P> {
    fn drop(&mut self) {
        // SAFETY: the guard borrows the live context, and its handle, GUID
        // and agent identify this exact open.
        let status = unsafe {
            (self.services.close_protocol)(
                self.handle.as_ptr(),
                &P::GUID,
                self.image.as_ptr(),
                ptr::null_mut(),
            )
        };
        assert_eq!(status, Status::SUCCESS, "failed to close EFI protocol");
    }
}

// Compiled only by the firmware context's lifetime contract test.
#[cfg(any(
    someboot_boot_context_contract = "valid",
    someboot_boot_context_contract = "invalid"
))]
const _: () = {
    fn check(boot: FirmwareBootContext, handle: Handle) {
        let protocol = boot
            .open_protocol_exclusive::<uefi::proto::rng::Rng>(handle)
            .unwrap();
        #[cfg(someboot_boot_context_contract = "valid")]
        drop(protocol);
        let _ = boot.exit_boot_services();
        #[cfg(someboot_boot_context_contract = "invalid")]
        drop(protocol);
    }

    let _ = check;
};
