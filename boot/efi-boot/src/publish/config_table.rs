//! Publication and restoration of an EFI configuration table.

use core::{
    ffi::c_void,
    ptr::{self, NonNull},
};

use uefi::{
    Guid, Status,
    boot::{self, AllocateType, MemoryType},
};
use uefi_raw::table::boot::PAGE_SIZE;

enum TableAllocation {
    Pool(NonNull<u8>),
    Pages { address: NonNull<u8>, count: usize },
}

impl TableAllocation {
    /// Releases the backing allocation once firmware no longer references it.
    ///
    /// # Safety
    /// Firmware must no longer reference this allocation, and Boot Services
    /// must still be active.
    unsafe fn free(self) -> Result<(), Status> {
        match self {
            Self::Pool(allocation) => {
                // SAFETY: forwarded from the caller's release contract.
                unsafe { boot::free_pool(allocation) }
            }
            Self::Pages { address, count } => {
                // SAFETY: forwarded from the caller's release contract.
                unsafe { boot::free_pages(address, count) }
            }
        }
        .map_err(|error| error.status())
    }
}

/// A firmware table backed by a Boot Services allocation that survives exit.
#[must_use]
pub struct ConfigTablePublication {
    guid: &'static Guid,
    allocation: TableAllocation,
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
        unsafe { Self::install_allocated(guid, TableAllocation::Pool(allocation), allocation) }
    }

    /// Publishes an initialized byte slice in dedicated page-aligned storage.
    ///
    /// Trailing bytes in the final allocated page are zero-filled.
    ///
    /// # Safety
    /// The bytes must satisfy the layout, alignment, memory-type, and lifetime
    /// requirements expected by consumers of this GUID. The caller owns
    /// mutations for the GUID until revocation, and the previous table must
    /// remain valid if restored.
    pub unsafe fn install_bytes(
        guid: &'static Guid,
        memory_type: MemoryType,
        bytes: &[u8],
    ) -> Result<Self, Status> {
        if bytes.is_empty() {
            return Err(Status::INVALID_PARAMETER);
        }
        let count = page_count(bytes.len()).ok_or(Status::BAD_BUFFER_SIZE)?;
        let address = boot::allocate_pages(AllocateType::AnyPages, memory_type, count)
            .map_err(|error| error.status())?;
        let total = count * PAGE_SIZE;
        // SAFETY: the newly allocated pages are exclusive and cover `bytes.len()`.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), address.as_ptr(), bytes.len());
            ptr::write_bytes(address.as_ptr().add(bytes.len()), 0, total - bytes.len());
        }
        // SAFETY: the page allocation retains the bytes, and the caller owns this GUID.
        unsafe { Self::install_allocated(guid, TableAllocation::Pages { address, count }, address) }
    }

    /// Restores the previous table while Boot Services remain active.
    pub fn revoke(self) -> Result<(), Status> {
        // SAFETY: the caller owns the GUID and the previous pointer is valid.
        unsafe { boot::install_configuration_table(self.guid, self.previous) }
            .map_err(|error| error.status())?;
        // SAFETY: firmware no longer references the allocation.
        unsafe { self.allocation.free() }
    }

    /// # Safety
    /// `table` must stay valid for `guid` inside `allocation`, and the caller
    /// must own mutations for `guid` until revocation.
    unsafe fn install_allocated(
        guid: &'static Guid,
        allocation: TableAllocation,
        table: NonNull<u8>,
    ) -> Result<Self, Status> {
        let previous = previous_table(guid);
        // SAFETY: `allocation` backs `table`, and the caller owns `guid`.
        if let Err(error) =
            unsafe { boot::install_configuration_table(guid, table.as_ptr().cast()) }
        {
            // SAFETY: failed publication never exposed this allocation.
            let _ = unsafe { allocation.free() };
            return Err(error.status());
        }
        Ok(Self {
            guid,
            allocation,
            previous,
        })
    }
}

fn previous_table(guid: &Guid) -> *mut c_void {
    uefi::system::with_config_table(|tables| {
        tables
            .iter()
            .find(|table| table.guid == *guid)
            .map_or(core::ptr::null_mut(), |table| table.address.cast_mut())
    })
}

fn page_count(len: usize) -> Option<usize> {
    len.checked_add(PAGE_SIZE - 1)
        .map(|total| total / PAGE_SIZE)
}
