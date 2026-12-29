//! Publication and restoration of an EFI configuration table.

use core::{ffi::c_void, ptr::NonNull};

use uefi::{
    Guid, Status,
    boot::{self, MemoryType},
};

/// A firmware table backed by a pool allocation that survives Boot Services.
#[must_use]
pub struct ConfigTablePublication {
    guid: &'static Guid,
    allocation: NonNull<u8>,
    previous: *mut c_void,
}

impl ConfigTablePublication {
    /// Publishes a record in EFI RuntimeServicesData.
    ///
    /// # Safety
    /// The record must have the layout and lifetime expected by consumers of
    /// this GUID. The caller owns mutations for the GUID until revocation, and
    /// the previous table must remain valid if restored.
    pub unsafe fn install<T: Copy>(guid: &'static Guid, record: T) -> Result<Self, Status> {
        let previous = uefi::system::with_config_table(|tables| {
            tables
                .iter()
                .find(|table| table.guid == *guid)
                .map_or(core::ptr::null_mut(), |table| table.address.cast_mut())
        });
        let allocation = boot::allocate_pool(MemoryType::RUNTIME_SERVICES_DATA, size_of::<T>())
            .map_err(|error| error.status())?;
        let slot = allocation.cast::<T>().as_ptr();
        if !slot.is_aligned() {
            // SAFETY: this allocation has not been published.
            let _ = unsafe { boot::free_pool(allocation) };
            return Err(Status::UNSUPPORTED);
        }
        // SAFETY: the pool allocation is aligned, exclusive and large enough.
        unsafe { slot.write(record) };
        // SAFETY: the pool retains the record, and the caller owns this GUID.
        if let Err(error) =
            unsafe { boot::install_configuration_table(guid, allocation.as_ptr().cast()) }
        {
            // SAFETY: failed publication never exposed the allocation.
            let _ = unsafe { boot::free_pool(allocation) };
            return Err(error.status());
        }
        Ok(Self {
            guid,
            allocation,
            previous,
        })
    }

    /// Restores the previous table while Boot Services remain active.
    pub fn revoke(self) -> Result<(), Status> {
        // SAFETY: the caller owns the GUID and the previous pointer is valid.
        unsafe { boot::install_configuration_table(self.guid, self.previous) }
            .map_err(|error| error.status())?;
        // SAFETY: firmware no longer references the allocation.
        unsafe { boot::free_pool(self.allocation) }.map_err(|error| error.status())
    }
}
