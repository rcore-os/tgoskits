//! EFI descriptor ownership shared by loader preflight and kernel takeover.

use efi_boot::{FirmwareTables, tables::MemoryAttributesTable};
use kernutil::memory::{
    MemoryCache, MemoryDescriptor as Descriptor, MemoryMapping, MemoryType as Kind,
};
use ranges_ext::{RangeError, RangeOp};
use uefi::{
    Status,
    boot::{MemoryAttribute, MemoryDescriptor, MemoryType},
};

use super::{MemoryMap, insert_memory_descriptor, normalize_fdt_address};

/// Project the inventory for capacity checks, without installing mappings.
/// Keep UC-only runtime RAM distinct from write-back RAM. The receiving
/// kernel checks its own uncached mapping capability before takeover.
///
/// # Safety
/// Descriptors and optional memory attributes must come from the same
/// validated EFI map. Firmware table storage, including any FDT header,
/// must stay readable in the active firmware mappings during this call.
pub unsafe fn project_inventory(
    inventory: &mut MemoryMap,
    tables: &FirmwareTables<'_>,
    entries: impl Iterator<Item = MemoryDescriptor>,
    attributes: Option<&MemoryAttributesTable<'_>>,
) -> Result<(), Status> {
    // SAFETY: forward the same validated entries and attributes while
    // firmware storage remains readable. No table reference escapes.
    unsafe { prepare_inventory(inventory, tables, entries, attributes, true) }
}

/// Classify a snapshot using the requested runtime mapping capabilities.
///
/// # Safety
/// The descriptors and attributes must belong to one validated snapshot.
/// Its firmware tables and FDT header must remain mapped for this call.
pub(crate) unsafe fn prepare_inventory(
    inventory: &mut MemoryMap,
    tables: &FirmwareTables<'_>,
    entries: impl Iterator<Item = MemoryDescriptor>,
    attributes: Option<&MemoryAttributesTable<'_>>,
    explicit_uncached_ram: bool,
) -> Result<(), Status> {
    let retained = tables.retained_storage()?;
    let overlaps = |a: &core::ops::Range<usize>, b: &core::ops::Range<usize>| {
        a.start < b.end && b.start < a.end
    };
    inventory.clear();
    let mut insert = |region| {
        insert_memory_descriptor(inventory, region).map_err(|error| match error {
            RangeError::Capacity => Status::OUT_OF_RESOURCES,
            RangeError::Conflict { .. } => Status::COMPROMISED_DATA,
        })
    };
    for descriptor in entries {
        let mut region = classify_boot_memory(tables, &descriptor, explicit_uncached_ram)?;
        // These types otherwise become ordinary reserved intervals and
        // would appear to provide RAM backing after normalization.
        if matches!(descriptor.ty, MemoryType::UNUSABLE | MemoryType::UNACCEPTED)
            && retained.iter().any(|table| {
                let start = normalize_fdt_address(table.start);
                !table.is_empty() && overlaps(&region.range(), &(start..start + table.len()))
            })
        {
            return Err(Status::COMPROMISED_DATA);
        }
        if let Some(extent) = attributes.map(|table| table.physical_extent())
            && region.memory_type == Kind::Free
            && overlaps(&region.range(), &extent)
        {
            region.memory_type = Kind::Reserved;
            region.mapping = region.memory_type.default_mapping();
        }
        let Some(table) = attributes.filter(|_| {
            region.memory_type == Kind::FirmwareRuntime && !is_device_descriptor(&descriptor)
        }) else {
            insert(region)?;
            continue;
        };
        insert_runtime_regions(region, table.entries(), &mut insert)?;
    }
    Ok(())
}

pub(crate) fn insert_runtime_regions(
    region: Descriptor,
    entries: impl Iterator<Item = MemoryDescriptor>,
    mut insert: impl FnMut(Descriptor) -> Result<(), Status>,
) -> Result<(), Status> {
    let range = region.range();
    let mut cursor = range.start;
    for entry in entries.filter(|entry| range.contains(&(entry.phys_start as usize))) {
        let start = entry.phys_start as usize;
        let end = start + entry.page_count as usize * uefi_raw::table::boot::PAGE_SIZE;
        if start != cursor || end > range.end {
            return Err(Status::COMPROMISED_DATA);
        }
        let MemoryMapping::Mapped { cache, .. } = region.mapping else {
            return Err(Status::COMPROMISED_DATA);
        };
        let mapping = MemoryMapping::Mapped {
            cache,
            writable: !entry.att.contains(MemoryAttribute::READ_ONLY),
            executable: !entry.att.contains(MemoryAttribute::EXECUTE_PROTECT),
        };
        insert(Descriptor {
            mapping,
            ..region.clone_with_range(start..end)
        })?;
        cursor = end;
    }
    if cursor == range.start {
        insert(region)?;
    } else if cursor != range.end {
        return Err(Status::COMPROMISED_DATA);
    }
    Ok(())
}

pub(crate) fn classify_boot_memory(
    system: &FirmwareTables<'_>,
    memory: &MemoryDescriptor,
    explicit_uncached_ram: bool,
) -> Result<Descriptor, Status> {
    let start = memory.phys_start as usize;
    // The EFI map reader checked page alignment, length and exclusive end.
    let end = start + memory.page_count as usize * uefi_raw::table::boot::PAGE_SIZE;
    let range = start..end;
    if memory.att.contains(MemoryAttribute::RUNTIME) {
        let device = is_device_descriptor(memory);
        let mapping = runtime_memory_mapping(memory.att, device, explicit_uncached_ram)?;
        return Ok(Descriptor {
            mapping,
            ..Descriptor::new_with_range(range, Kind::FirmwareRuntime)
        });
    }
    let mut kind = match memory.ty {
        MemoryType::CONVENTIONAL
        | MemoryType::BOOT_SERVICES_CODE
        | MemoryType::BOOT_SERVICES_DATA
        | MemoryType::LOADER_CODE
        | MemoryType::LOADER_DATA => Kind::Free,
        MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE => Kind::Mmio,
        _ => Kind::Reserved,
    };
    if kind == Kind::Free && retains_firmware_storage(system, memory) {
        kind = Kind::Reserved;
    }
    Ok(Descriptor::new_with_range(range, kind))
}

pub(crate) fn retains_firmware_storage(
    system: &FirmwareTables<'_>,
    memory: &MemoryDescriptor,
) -> bool {
    #[cfg(target_os = "uefi")]
    let normalize = |address: usize| address as u64;
    #[cfg(not(target_os = "uefi"))]
    let normalize = |address: usize| crate::mem::virt_to_phys(address as *const u8) as u64;
    let overlaps = |address: usize, bytes: usize| {
        let physical = normalize(address);
        let end = physical
            .checked_add(bytes as u64)
            .expect("EFI table range overflows");
        let memory_end = memory
            .phys_start
            .checked_add(
                memory
                    .page_count
                    .checked_mul(4096)
                    .expect("EFI map length overflows"),
            )
            .expect("EFI descriptor overflows");
        address != 0 && bytes != 0 && physical < memory_end && memory.phys_start < end
    };
    if system
        .retained_storage()
        .expect("invalid EFI table extents")
        .into_iter()
        .any(|range| overlaps(range.start, range.len()))
    {
        return true;
    }
    system.with_config_table(|entries| {
        entries.iter().any(|entry| {
            let address = entry.address as usize;
            if address == 0 {
                return false;
            }
            let bytes = if entry.guid == efi_boot::tables::FDT_TABLE_GUID {
                #[cfg(target_os = "uefi")]
                let pointer = address as *mut u8;
                #[cfg(not(target_os = "uefi"))]
                let pointer = crate::mem::phys_to_virt(normalize(address) as usize);
                // SAFETY: EFI supplies the FDT allocation and its header is
                // still mapped. Preserve its backing even across descriptors.
                unsafe { fdt_raw::Header::from_ptr(pointer) }
                    .map_or(1, |header| header.totalsize as usize)
            } else if entry.guid == crate::handoff::protocol::HANDOFF_GUID {
                core::mem::size_of::<crate::handoff::protocol::HandoffRecord>()
            } else {
                1
            };
            overlaps(address, bytes)
        })
    })
}

pub(crate) fn is_device_descriptor(entry: &MemoryDescriptor) -> bool {
    #[cfg(any(target_arch = "loongarch64", test))]
    if crate::loongson::is_misc_aperture(entry) {
        return true;
    }
    matches!(entry.ty, MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE)
}

/// Selects a runtime cache mode and the access policy for memory without a MAT entry.
pub(crate) fn runtime_memory_mapping(
    attributes: uefi::boot::MemoryAttribute,
    device: bool,
    explicit_uncached_ram: bool,
) -> Result<MemoryMapping, Status> {
    use uefi::boot::MemoryAttribute as Attr;

    let cache = attributes
        & (Attr::UNCACHEABLE
            | Attr::WRITE_COMBINE
            | Attr::WRITE_THROUGH
            | Attr::WRITE_BACK
            | Attr::UNCACHABLE_EXPORTED
            | Attr::WRITE_PROTECT);
    if attributes.contains(Attr::ISA_VALID) {
        return Err(Status::UNSUPPORTED);
    }
    let cache = if device {
        // Device mappings use the platform's uncached I/O type (or its PMA).
        if !cache.is_empty() && !cache.contains(Attr::UNCACHEABLE) {
            return Err(Status::UNSUPPORTED);
        }
        MemoryCache::Device
    } else if cache.is_empty() || cache.contains(Attr::WRITE_BACK) {
        // Capability bits can coexist. Use ordinary RAM when supported or
        // when firmware has left cacheability unspecified.
        MemoryCache::Normal
    } else if explicit_uncached_ram && cache.contains(Attr::UNCACHEABLE) {
        MemoryCache::Uncached
    } else {
        return Err(Status::UNSUPPORTED);
    };
    Ok(MemoryMapping::Mapped {
        cache,
        // GetMemoryMap reports access capabilities. UEFI 2.11 §4.6.3
        // requires compatibility with unprotected runtime RAM without MAT.
        writable: true,
        executable: !device,
    })
}
