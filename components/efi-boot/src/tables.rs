//! Access to EFI configuration tables.

use core::{ffi::c_void, marker::PhantomData, ops::Range, ptr::NonNull};

use uefi::{
    Guid, Status,
    boot::{MemoryAttribute, MemoryDescriptor, MemoryType},
    guid,
    table::cfg::ConfigTableEntry,
};
use uefi_raw::table::{runtime::RuntimeServices, system::SystemTable};

/// GUID of the EFI configuration table containing a flattened device tree.
pub const FDT_TABLE_GUID: Guid = guid!("b1b621d5-f19c-41a5-830b-d9152c69aae0");

/// Read-only metadata from a firmware system table in its current address space.
pub struct FirmwareTables<'firmware> {
    system: NonNull<SystemTable>,
    live: PhantomData<&'firmware SystemTable>,
}

impl FirmwareTables<'_> {
    /// Borrows metadata at a firmware ABI boundary.
    ///
    /// # Safety
    /// The system table and its initialized configuration entries must remain
    /// readable in the current address space throughout this borrow. The
    /// configuration array must not change while it is being read.
    pub unsafe fn from_raw(system: NonNull<SystemTable>) -> Self {
        Self {
            system,
            live: PhantomData,
        }
    }

    fn table(&self) -> &SystemTable {
        // SAFETY: the owning EFI context or ABI boundary keeps this table mapped.
        unsafe { self.system.as_ref() }
    }

    /// Returns the address range occupied by the system table.
    pub fn system_table_range(&self) -> Result<Range<usize>, Status> {
        table_range(self.system.as_ptr() as usize, size_of::<SystemTable>())
    }

    /// Returns storage reachable directly from the system table after exit.
    pub fn retained_storage(&self) -> Result<[Range<usize>; 4], Status> {
        let table = self.table();
        let configuration_bytes = table
            .number_of_configuration_table_entries
            .checked_mul(size_of::<ConfigTableEntry>())
            .ok_or(Status::COMPROMISED_DATA)?;
        Ok([
            self.system_table_range()?,
            table_range(table.firmware_vendor as usize, 1)?,
            table_range(
                table.runtime_services as usize,
                size_of::<RuntimeServices>(),
            )?,
            table_range(table.configuration_table as usize, configuration_bytes)?,
        ])
    }

    /// Reads the Memory Attributes Table within the final firmware map.
    ///
    /// # Safety
    /// The firmware must keep table storage readable for this borrow. The
    /// address translator must resolve the current firmware address to its
    /// physical address in the supplied map.
    pub unsafe fn memory_attributes(
        &self,
        map: &crate::RawBootMemoryMap<'_>,
        to_physical: impl FnOnce(usize) -> usize,
    ) -> Result<Option<MemoryAttributesTable<'_>>, Status> {
        let address = self.with_config_table(|tables| {
            tables
                .iter()
                .find(|entry| entry.guid == ConfigTableEntry::MEMORY_ATTRIBUTES_GUID)
                .map(|entry| NonNull::new(entry.address.cast_mut().cast::<u8>()))
        });
        let Some(address) = address else {
            return Ok(None);
        };
        let address = address.ok_or(Status::COMPROMISED_DATA)?;
        let start = to_physical(address.as_ptr() as usize);
        let mut backing = memory_extent(start, size_of::<MemoryAttributesHeader>())?;
        let limit = map
            .entries()
            .filter(|entry| !matches!(entry.ty, MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE))
            .find_map(|entry| {
                let extent = descriptor_extent(&entry)?;
                (extent.start <= backing.start && backing.end <= extent.end).then_some(extent.end)
            })
            .ok_or(Status::COMPROMISED_DATA)?;
        // SAFETY: the firmware owns the readable header and the final map
        // covers its full extent. EFI descriptors use native byte order.
        let header = unsafe {
            address
                .cast::<MemoryAttributesHeader>()
                .as_ptr()
                .read_unaligned()
        };
        let stride = header.descriptor_size as usize;
        if !matches!(header.version, 1 | 2) || stride < size_of::<MemoryDescriptor>() {
            return Err(Status::COMPROMISED_DATA);
        }
        let bytes = (header.entry_count as usize)
            .checked_mul(stride)
            .ok_or(Status::COMPROMISED_DATA)?;
        let length = size_of::<MemoryAttributesHeader>()
            .checked_add(bytes)
            .ok_or(Status::COMPROMISED_DATA)?;
        backing = memory_extent(start, length)?;
        if backing.end > limit || length > isize::MAX as usize {
            return Err(Status::COMPROMISED_DATA);
        }
        // SAFETY: the checked extent belongs to the readable firmware table.
        let descriptor_bytes = unsafe {
            core::slice::from_raw_parts(
                address.as_ptr().add(size_of::<MemoryAttributesHeader>()),
                bytes,
            )
        };
        let table = MemoryAttributesTable {
            descriptor_bytes,
            stride,
            physical_extent: backing,
        };
        let mut end = 0;
        for entry in table.entries() {
            let range = descriptor_extent(&entry).ok_or(Status::COMPROMISED_DATA)?;
            if range.start < end || !range.start.is_multiple_of(4096) {
                return Err(Status::COMPROMISED_DATA);
            }
            if !map.entries().any(|parent| {
                parent.ty == entry.ty
                    && parent.att.contains(MemoryAttribute::RUNTIME)
                    && descriptor_extent(&parent).is_some_and(|parent| {
                        parent.start <= range.start && range.end <= parent.end
                    })
            }) {
                return Err(Status::COMPROMISED_DATA);
            }
            end = range.end;
        }
        Ok(Some(table))
    }

    /// Reports whether firmware provided a Boot Services table pointer.
    pub fn has_boot_services(&self) -> bool {
        !self.table().boot_services.is_null()
    }

    /// Reads the configuration entries without retaining a borrow.
    pub fn with_config_table<R>(&self, read: impl FnOnce(&[ConfigTableEntry]) -> R) -> R {
        let table = self.table();
        let count = table.number_of_configuration_table_entries;
        if count == 0 {
            return read(&[]);
        }
        let entries = table.configuration_table.cast::<ConfigTableEntry>();
        assert!(
            !entries.is_null() && entries.is_aligned(),
            "invalid EFI configuration entries"
        );
        assert!(count <= isize::MAX as usize / size_of::<ConfigTableEntry>());
        // SAFETY: the context owns count live entries. The raw entries and
        // ConfigTableEntry both have the UEFI GUID-plus-pointer layout.
        read(unsafe { core::slice::from_raw_parts(entries, count) })
    }
}

#[repr(C)]
struct MemoryAttributesHeader {
    version: u32,
    entry_count: u32,
    descriptor_size: u32,
    _flags: u32,
}

/// Runtime code/data permissions reported by EFI, with the original stride.
pub struct MemoryAttributesTable<'firmware> {
    descriptor_bytes: &'firmware [u8],
    stride: usize,
    physical_extent: Range<usize>,
}

impl MemoryAttributesTable<'_> {
    /// Returns the underlying allocation while firmware still owns it.
    pub fn physical_extent(&self) -> Range<usize> {
        self.physical_extent.clone()
    }

    /// Iterates over attributes for runtime code and data only.
    pub fn entries(&self) -> impl Iterator<Item = MemoryDescriptor> + '_ {
        self.descriptor_bytes
            .chunks_exact(self.stride)
            .map(|entry| {
                // SAFETY: each validated stride contains a descriptor prefix.
                unsafe { entry.as_ptr().cast::<MemoryDescriptor>().read_unaligned() }
            })
            .filter(|entry| {
                matches!(
                    entry.ty,
                    MemoryType::RUNTIME_SERVICES_CODE | MemoryType::RUNTIME_SERVICES_DATA
                ) && entry.att.contains(MemoryAttribute::RUNTIME)
            })
    }
}

fn descriptor_extent(entry: &MemoryDescriptor) -> Option<Range<usize>> {
    let size = (entry.page_count as usize).checked_mul(uefi_raw::table::boot::PAGE_SIZE)?;
    let start = entry.phys_start as usize;
    (size != 0).then_some(start..start.checked_add(size)?)
}

fn memory_extent(start: usize, len: usize) -> Result<Range<usize>, Status> {
    Ok(start..start.checked_add(len).ok_or(Status::COMPROMISED_DATA)?)
}

fn table_range(start: usize, size: usize) -> Result<Range<usize>, Status> {
    let end = if start == 0 {
        0
    } else {
        start.checked_add(size).ok_or(Status::COMPROMISED_DATA)?
    };
    Ok(start..end)
}

/// Returns the FDT table address if firmware published one.
pub fn find_fdt_address(table: &[ConfigTableEntry]) -> Option<*const c_void> {
    table
        .iter()
        .find(|entry| entry.guid == FDT_TABLE_GUID)
        .map(|entry| entry.address)
}

/// Returns the published ACPI revision and RSDP address, preferring ACPI 2.
pub fn find_acpi_address(table: &[ConfigTableEntry]) -> Option<(u8, *const c_void)> {
    let mut acpi1 = None;
    for entry in table {
        match entry.guid {
            ConfigTableEntry::ACPI2_GUID => {
                return (!entry.address.is_null()).then_some((2, entry.address));
            }
            ConfigTableEntry::ACPI_GUID if acpi1.is_none() => acpi1 = Some(entry.address),
            _ => {}
        }
    }
    acpi1
        .filter(|address| !address.is_null())
        .map(|address| (1, address))
}
