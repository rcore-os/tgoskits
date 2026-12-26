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
use uefi_raw::{
    protocol::console::SimpleTextOutputProtocol,
    table::{
        boot::{AllocateType as RawAllocateType, BootServices},
        system::SystemTable,
    },
};

use crate::{
    memory_map::{MemoryMapBuffer, RawBootMemoryMap, read_memory_map},
    runtime::{FirmwareRuntimeContext, reset_using_system_table, supports_virtual_address_map},
    tables::FirmwareTables,
};

const EXIT_ATTEMPTS: usize = 3;

/// A stale key invalidates the entire candidate, including any exclusive
/// mapping workspace it owns. Only the candidate matching the accepted key
/// may be consumed after exit.
fn exit_with_retry<T>(
    mut prepare: impl FnMut() -> core::result::Result<(usize, T), Status>,
    mut exit: impl FnMut(usize) -> Status,
) -> core::result::Result<T, ExitFailure> {
    for attempt in 0..EXIT_ATTEMPTS {
        let (key, candidate) = prepare().map_err(|status| {
            if attempt == 0 {
                ExitFailure::Before(status)
            } else {
                ExitFailure::Attempted(status)
            }
        })?;
        match exit(key) {
            Status::SUCCESS => return Ok(candidate),
            Status::INVALID_PARAMETER => drop(candidate),
            status => return Err(ExitFailure::Attempted(status)),
        }
    }
    Err(ExitFailure::Attempted(Status::INVALID_PARAMETER))
}

#[derive(Debug)]
enum ExitFailure {
    Before(Status),
    Attempted(Status),
}

/// Failure to take ownership from UEFI.
pub enum ExitBootServicesError {
    /// No exit call was made. The original context can still be used.
    BeforeExit {
        /// Original boot context, still usable after the failed preparation.
        boot: FirmwareBootContext,
        /// Firmware status returned before `ExitBootServices` was invoked.
        status: Status,
    },
    /// Firmware may have partially shut down. Ordinary Boot Services are unavailable.
    AfterExitAttempt {
        /// Runtime-services view available for post-attempt recovery or reset.
        runtime: FirmwareRuntimeContext,
        /// Firmware status returned by the failed exit attempt.
        status: Status,
    },
}

/// Exclusive firmware entry context owned by the boot CPU.
pub struct FirmwareBootContext {
    system: NonNull<SystemTable>,
    image: Handle,
}

impl FirmwareBootContext {
    /// # Safety
    /// Call once from the owning EFI entry with its valid image handle.
    /// The system table, Boot Services, and configuration entries must remain
    /// mapped and valid until the context is consumed. Any Runtime Properties
    /// entry must be readable through the length of its published structure. This entry owns firmware
    /// access, and no other context may use or exit services concurrently.
    pub unsafe fn new(system: NonNull<SystemTable>, image: Handle) -> Self {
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

    /// Returns the firmware handle of the currently executing image.
    pub fn image_handle(&self) -> Handle {
        self.image
    }

    /// Borrows the system table's read-only firmware metadata.
    pub fn tables(&self) -> FirmwareTables<'_> {
        // SAFETY: the returned view borrows the live boot context.
        unsafe { FirmwareTables::from_raw(self.system) }
    }

    /// Reports firmware support for converting Runtime Services addresses.
    ///
    /// A missing Runtime Services table is reported as `Status::UNSUPPORTED`.
    pub fn supports_virtual_address_map(&self) -> core::result::Result<bool, Status> {
        // SAFETY: the context owns the live system table and its runtime
        // properties entry if present.
        if unsafe { self.system.as_ref().runtime_services.is_null() } {
            return Err(Status::UNSUPPORTED);
        }
        self.tables().with_config_table(|tables| {
            // SAFETY: firmware provides this published table for the lifetime
            // of the context.
            unsafe { supports_virtual_address_map(tables) }
        })
    }

    /// Provides the live console protocol to an EFI console adapter.
    ///
    /// # Safety
    /// Only the owning boot CPU may access the protocol and accesses must
    /// exclude reentry. The adapter must stop using it before the context is
    /// dropped or ExitBootServices is attempted.
    pub unsafe fn console_output(&self) -> *mut SimpleTextOutputProtocol {
        // SAFETY: the context owns the live EFI system table.
        unsafe { self.system.as_ref().stdout }
    }

    /// Resets firmware using the currently mapped Runtime Services.
    pub fn reset(self, status: Status) -> ! {
        // SAFETY: ownership of the boot context guarantees live firmware mappings.
        unsafe { reset_using_system_table(self.system, status) }
    }

    /// Validates each candidate memory map and exits using that map's key.
    ///
    /// The caller supplies the aligned buffer before entering this routine. On
    /// success the returned runtime context has no Boot Services capability and
    /// the memory map borrows the buffer. Pre-exit validation errors return the
    /// live boot context, and errors after an exit attempt consume it.
    ///
    /// # Safety
    ///
    /// The caller must retire every external Boot Services user before calling.
    /// The validator must not call firmware, alter the candidate memory map,
    /// or retain its borrowed data. Once exit is attempted, the validator must
    /// remain safe even if firmware has partially shut down. The success hook
    /// runs immediately after exit and must not use Boot Services.
    pub unsafe fn exit_validated<'a, T, const N: usize>(
        self,
        buffer: &'a mut MemoryMapBuffer<N>,
        mut validate: impl FnMut(
            &RawBootMemoryMap<'_>,
            FirmwareTables<'_>,
        ) -> core::result::Result<T, Status>,
        on_exit: impl FnOnce(),
    ) -> core::result::Result<
        (FirmwareRuntimeContext, RawBootMemoryMap<'a>, T),
        ExitBootServicesError,
    > {
        let services = match self.services() {
            Ok(services) => services,
            Err(error) => {
                return Err(ExitBootServicesError::BeforeExit {
                    boot: self,
                    status: error.status(),
                });
            }
        };
        let (get_memory_map, exit_boot_services) =
            (services.get_memory_map, services.exit_boot_services);
        let after_attempt = |status| ExitBootServicesError::AfterExitAttempt {
            // SAFETY: a failed exit can shut Boot Services down. Runtime
            // Services retain their original firmware mappings for reset.
            runtime: unsafe { FirmwareRuntimeContext::from_raw(self.system) },
            status,
        };
        let candidate = exit_with_retry(
            || {
                // SAFETY: firmware permits a fresh GetMemoryMap after a stale key.
                let map = unsafe { read_memory_map(get_memory_map, buffer) }?;
                let plan = validate(&map, self.tables())?;
                Ok((map.layout.key, (map.layout, plan)))
            },
            // SAFETY: the validator has returned and no protocol borrow is live.
            |key| unsafe { exit_boot_services(self.image.as_ptr(), key) },
        );
        let (layout, prepared) = match candidate {
            Ok(result) => result,
            Err(ExitFailure::Before(status)) => {
                return Err(ExitBootServicesError::BeforeExit { boot: self, status });
            }
            Err(ExitFailure::Attempted(status)) => return Err(after_attempt(status)),
        };
        on_exit();
        // SAFETY: the accepted map and the runtime context outlive Boot Services.
        let runtime = unsafe { FirmwareRuntimeContext::from_raw(self.system) };
        Ok((runtime, buffer.view(layout), prepared))
    }

    /// Allocates `count` firmware pages of type `ty` using the given placement rule.
    ///
    /// The returned pointer is guaranteed to be non-null. Firmware allocation
    /// errors are returned unchanged.
    pub fn allocate_pages(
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
    pub unsafe fn free_pages(&self, address: NonNull<u8>, count: usize) -> Result {
        let services = self.services()?;
        // SAFETY: the caller relinquishes these pages to the live firmware allocator.
        unsafe { (services.free_pages)(address.as_ptr() as u64, count) }.to_result()
    }

    /// Allocates a firmware pool block of `size` bytes with memory type `ty`.
    ///
    /// Returns a non-null pointer or the firmware allocation error.
    pub fn allocate_pool(&self, ty: MemoryType, size: usize) -> Result<NonNull<u8>> {
        let services = self.services()?;
        let mut address = ptr::null_mut();
        // SAFETY: the live firmware owns the allocator and writes to a local pointer slot.
        unsafe { (services.allocate_pool)(ty, size, &mut address) }.to_result()?;
        NonNull::new(address).ok_or_else(|| Status::OUT_OF_RESOURCES.into())
    }

    /// # Safety
    /// The pointer must own an unpublished pool allocation from this Boot Services instance.
    pub unsafe fn free_pool(&self, address: NonNull<u8>) -> Result {
        let services = self.services()?;
        // SAFETY: the caller relinquishes this allocation to the live firmware allocator.
        unsafe { (services.free_pool)(address.as_ptr()) }.to_result()
    }

    /// # Safety
    /// The installed table must stay valid as long as firmware can expose its GUID.
    pub unsafe fn install_configuration_table(
        &self,
        guid: &uefi::Guid,
        address: *const core::ffi::c_void,
    ) -> Result {
        let services = self.services()?;
        // SAFETY: the caller retains the table storage after publication.
        unsafe { (services.install_configuration_table)(guid, address) }.to_result()
    }

    /// Returns the first handle that exposes protocol `P`.
    ///
    /// Returns `Status::NOT_FOUND` when no handle implements the protocol.
    pub fn get_handle_for_protocol<P: ProtocolPointer + ?Sized>(&self) -> Result<Handle> {
        let mut first = None;
        self.visit_protocol_handles::<P>(|handle| {
            first.get_or_insert(handle);
        })?;
        first.ok_or_else(|| Status::NOT_FOUND.into())
    }

    /// Visit matching handles without retaining the firmware pool allocation.
    pub fn visit_protocol_handles<P: ProtocolPointer + ?Sized>(
        &self,
        mut visit: impl FnMut(Handle),
    ) -> Result<()> {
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
        if !buffer.is_null() {
            for index in 0..count {
                // SAFETY: firmware returned an array of count handles. The
                // visitor receives a copy, never a reference into the pool.
                if let Some(handle) = unsafe { Handle::from_ptr(buffer.add(index).read()) } {
                    visit(handle);
                }
            }
            // SAFETY: no references into the owned array survive iteration.
            unsafe { (services.free_pool)(buffer.cast()) }.to_result()?;
        }
        Ok(())
    }

    /// Resolves `path` for protocol `P` and returns the matching device handle.
    ///
    /// On success, `path` is advanced past the consumed device-path nodes.
    pub fn locate_device_path<P: ProtocolPointer + ?Sized>(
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

    /// Opens protocol `P` on `handle` exclusively for the current image.
    ///
    /// Returns an RAII guard that closes the protocol when dropped.
    pub fn open_protocol_exclusive<P: ProtocolPointer + ?Sized>(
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

    /// Opens the boot image's `SimpleFileSystem` protocol exclusively.
    pub fn get_image_file_system(&self, handle: Handle) -> Result<Protocol<'_, SimpleFileSystem>> {
        let image = self.open_protocol_exclusive::<LoadedImage>(handle)?;
        let device = image.device().ok_or(Status::UNSUPPORTED)?;
        let path = self.open_protocol_exclusive::<DevicePath>(device)?;
        self.open_protocol_exclusive(self.locate_device_path::<SimpleFileSystem>(&mut &*path)?)
    }
}

/// An exclusively opened protocol. Boot callers drop it before exiting services.
pub struct Protocol<'boot, P: ProtocolPointer + ?Sized> {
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

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use super::*;

    #[test]
    fn stale_exit_key_releases_the_old_plan_before_validation_restarts() {
        let workspace = RefCell::new(0usize);
        let mut next_key = 40;
        let plan = exit_with_retry(
            || {
                next_key += 1;
                let mut candidate = workspace.borrow_mut();
                *candidate = next_key;
                Ok((next_key, candidate))
            },
            |key| match key {
                41 => Status::INVALID_PARAMETER,
                42 => Status::SUCCESS,
                _ => panic!("unexpected exit key"),
            },
        )
        .unwrap();
        assert_eq!(*plan, 42);
        drop(plan);

        let mut first = true;
        let error = exit_with_retry(
            || {
                if core::mem::take(&mut first) {
                    Ok((41, workspace.borrow_mut()))
                } else {
                    Err(Status::COMPROMISED_DATA)
                }
            },
            |_| Status::INVALID_PARAMETER,
        );
        assert!(matches!(
            error,
            Err(ExitFailure::Attempted(Status::COMPROMISED_DATA))
        ));
        assert!(workspace.try_borrow_mut().is_ok());
    }
}
