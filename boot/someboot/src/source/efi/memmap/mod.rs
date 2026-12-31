//! EFI descriptor ownership and conversion into kernel memory ranges.

use core::ops::Range;

use efi_boot::FirmwareTables;
use ranges_ext::RangeOp;
use uefi::boot::{MemoryAttribute, MemoryDescriptor, MemoryType};
#[cfg(test)]
use uefi_raw::table::system::SystemTable;

use crate::{ArchTrait, entry::ConsoleMemory, mem::overlaps};

mod descriptors;
pub(crate) use descriptors::is_device_descriptor;
use descriptors::{covers_initramfs_ram, covers_loader_data};

pub(crate) fn boot_data_reservations() -> impl Iterator<Item = crate::mem::MemoryDescriptor> {
    use crate::mem::{MemoryDescriptor, MemoryType};

    #[cfg(feature = "boot-resources")]
    // SAFETY: the boot CPU still owns the published startup arena.
    let resources = unsafe { crate::boot_resources::boot_snapshots() }
        .into_iter()
        .filter(|resource| resource.id != 0)
        .map(|resource| {
            MemoryDescriptor::new_aligned(
                resource.range.start as usize,
                resource.range.len as usize,
                MemoryType::BootData,
                4096,
            )
        });
    #[cfg(not(feature = "boot-resources"))]
    let resources = core::iter::empty();

    resources.chain(crate::boot_payload::staged_uefi().map(|(start, end)| {
        assert!(end.checked_add(crate::consts::PAGE_SIZE - 1).is_some());
        MemoryDescriptor::new_aligned(
            start,
            end - start,
            MemoryType::BootData,
            crate::consts::PAGE_SIZE,
        )
    }))
}

pub(super) fn prepare_inventory(
    inventory: &mut crate::mem::MemoryMap,
    tables: &FirmwareTables<'_>,
    map: &efi_boot::RawBootMemoryMap<'_>,
) -> Result<(), uefi::Status> {
    use ranges_ext::RangeError;
    use uefi::Status;

    if !staged_initramfs_is_backed(map.entries()) {
        return Err(Status::COMPROMISED_DATA);
    }
    let retained = tables.retained_storage()?;
    // SAFETY: the primary is still in the firmware mappings. Only the
    // validated final map is read and no firmware call changes the table.
    let attributes =
        unsafe { tables.memory_attributes(map, crate::arch::Arch::canonicalize_paddr)? };
    inventory.clear();
    let mut insert = |region| {
        crate::mem::insert_memory_descriptor(inventory, region).map_err(|error| match error {
            RangeError::Capacity => Status::OUT_OF_RESOURCES,
            RangeError::Conflict { .. } => Status::COMPROMISED_DATA,
        })
    };
    for descriptor in map.entries() {
        let mut region = classify_boot_memory(tables, &descriptor)?;
        // These types otherwise become ordinary reserved intervals and
        // would appear to provide RAM backing after normalization.
        if matches!(descriptor.ty, MemoryType::UNUSABLE | MemoryType::UNACCEPTED)
            && retained.iter().any(|table| {
                let start = crate::arch::Arch::canonicalize_paddr(table.start);
                !table.is_empty() && overlaps(&region.range(), &(start..start + table.len()))
            })
        {
            return Err(Status::COMPROMISED_DATA);
        }
        if let Some(extent) = attributes.as_ref().map(|table| table.physical_extent())
            && region.memory_type == crate::mem::MemoryType::Free
            && overlaps(&region.range(), &extent)
        {
            region.memory_type = crate::mem::MemoryType::Reserved;
            region.mapping = region.memory_type.default_mapping();
        }
        let Some(table) = attributes.as_ref().filter(|_| {
            region.memory_type == crate::mem::MemoryType::FirmwareRuntime
                && !is_device_descriptor(&descriptor)
        }) else {
            insert(region)?;
            continue;
        };
        insert_runtime_regions(region, table.entries(), &mut insert)?;
    }
    Ok(())
}

fn insert_runtime_regions(
    region: crate::mem::MemoryDescriptor,
    entries: impl Iterator<Item = MemoryDescriptor>,
    mut insert: impl FnMut(crate::mem::MemoryDescriptor) -> Result<(), uefi::Status>,
) -> Result<(), uefi::Status> {
    use uefi::Status;

    use crate::mem::MemoryMapping;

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
        insert(crate::mem::MemoryDescriptor {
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

fn classify_boot_memory(
    system: &FirmwareTables<'_>,
    memory: &MemoryDescriptor,
) -> Result<crate::mem::MemoryDescriptor, uefi::Status> {
    use crate::mem::{MemoryDescriptor as Descriptor, MemoryType as Kind};

    let start = memory.phys_start as usize;
    // The EFI map reader checked page alignment, length and exclusive end.
    let end = start + memory.page_count as usize * uefi_raw::table::boot::PAGE_SIZE;
    let range = start..end;
    if memory.att.contains(MemoryAttribute::RUNTIME) {
        let device = is_device_descriptor(memory);
        let mapping = descriptors::runtime_memory_mapping(
            memory.att,
            device,
            crate::arch::SUPPORTS_UNCACHED_RAM,
        )?;
        return Ok(Descriptor {
            mapping,
            ..Descriptor::new_with_range(range, Kind::FirmwareRuntime)
        });
    }
    let kind = {
        match memory.ty {
            MemoryType::CONVENTIONAL
            | MemoryType::BOOT_SERVICES_CODE
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::LOADER_CODE
            | MemoryType::LOADER_DATA => {
                if retains_firmware_storage(system, memory) {
                    Kind::Reserved
                } else {
                    Kind::Free
                }
            }
            MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE => Kind::Mmio,
            _ => Kind::Reserved,
        }
    };
    Ok(Descriptor::new_with_range(range, kind))
}

pub(crate) fn fdt_initramfs(
    fdt: Option<&fdt_raw::Fdt<'_>>,
    raw: &efi_boot::RawBootMemoryMap<'_>,
) -> Result<Option<crate::boot_payload::InitramfsRange>, uefi::Status> {
    let Some(fdt) = fdt.filter(|_| crate::boot_payload::staged_uefi().is_none()) else {
        return Ok(None);
    };
    crate::fdt::initramfs_from_fdt(fdt.clone(), |range| {
        covers_initramfs_ram(raw.entries(), range)
    })
    .map_err(boot_plan_status)
}

pub(crate) fn boot_plan_status(error: crate::mem::NoMapError) -> uefi::Status {
    match error {
        crate::mem::NoMapError::Capacity => uefi::Status::OUT_OF_RESOURCES,
        _ => uefi::Status::COMPROMISED_DATA,
    }
}

fn staged_initramfs_is_backed(entries: impl Iterator<Item = MemoryDescriptor> + Clone) -> bool {
    let Some((start, end)) = crate::boot_payload::staged_uefi() else {
        return true;
    };
    end.checked_next_multiple_of(crate::consts::PAGE_SIZE)
        .is_some_and(|limit| covers_loader_data(entries, &(start..limit)))
}

pub(crate) fn console_memory(
    system: &FirmwareTables<'_>,
    entries: impl Iterator<Item = MemoryDescriptor>,
    pages: &Range<usize>,
) -> ConsoleMemory {
    classify_console_descriptors(
        entries,
        |_, memory| retains_firmware_storage(system, memory),
        pages,
    )
}

fn classify_console_descriptors(
    entries: impl Iterator<Item = MemoryDescriptor>,
    mut retained: impl FnMut(usize, &MemoryDescriptor) -> bool,
    pages: &Range<usize>,
) -> ConsoleMemory {
    let mut result = ConsoleMemory::Available;
    let mut intersects_descriptor = false;
    for (index, memory) in entries.enumerate() {
        let start = memory.phys_start as usize;
        let end = memory.phys_start + memory.page_count * 4096;
        if memory.page_count == 0 || !overlaps(pages, &(start..end as usize)) {
            continue;
        }
        if retained(index, &memory) || result == ConsoleMemory::Reserved {
            return ConsoleMemory::Protected;
        }
        let runtime = memory.att.contains(MemoryAttribute::RUNTIME);
        let reserved = memory.ty == MemoryType::RESERVED && !runtime;
        #[cfg(any(test, target_arch = "loongarch64"))]
        let reserved = reserved || crate::loongson::is_uart_runtime_aperture(&memory, pages);
        if !intersects_descriptor && reserved && start <= pages.start && pages.end <= end as usize {
            result = ConsoleMemory::Reserved;
        } else if runtime || !matches!(memory.ty, MemoryType::CONVENTIONAL | MemoryType::MMIO) {
            // The final allocator view can coalesce these descriptors, or
            // release loader and Boot Services memory. Their original
            // ownership still vetoes claiming a UART page during bootstrap.
            return ConsoleMemory::Protected;
        }
        intersects_descriptor = true;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_protection_comes_from_the_memory_attributes_table() {
        use core::ptr::NonNull;

        use crate::mem::{MemoryCache, MemoryMapping};

        let mut system = SystemTable::default();
        // SAFETY: the local system table remains live and has no config entries.
        let tables = unsafe { FirmwareTables::from_raw(NonNull::from(&mut system)) };
        let memory = MemoryDescriptor {
            ty: MemoryType::RUNTIME_SERVICES_CODE,
            phys_start: 0x1000,
            page_count: 2,
            att: MemoryAttribute::RUNTIME
                | MemoryAttribute::WRITE_BACK
                | MemoryAttribute::READ_ONLY
                | MemoryAttribute::EXECUTE_PROTECT,
            ..MemoryDescriptor::default()
        };
        let parent = classify_boot_memory(&tables, &memory).unwrap();
        let runtime = MemoryAttribute::RUNTIME;
        let entries = [
            MemoryDescriptor {
                page_count: 1,
                att: runtime | MemoryAttribute::READ_ONLY,
                ..memory
            },
            MemoryDescriptor {
                phys_start: 0x2000,
                page_count: 1,
                att: runtime | MemoryAttribute::EXECUTE_PROTECT,
                ..memory
            },
        ];
        for (entries, expected) in [
            (
                &entries[..],
                &[(0x1000..0x2000, false, true), (0x2000..0x3000, true, false)][..],
            ),
            (&[][..], &[(0x1000..0x3000, true, true)][..]),
        ] {
            let mut inventory = crate::mem::MemoryMap::new();
            insert_runtime_regions(parent.clone(), entries.iter().copied(), |region| {
                inventory.push(region).unwrap();
                Ok(())
            })
            .unwrap();
            assert_eq!(inventory.len(), expected.len());
            for (region, (range, writable, executable)) in inventory.iter().zip(expected) {
                assert_eq!(region.range(), *range);
                assert_eq!(
                    region.mapping,
                    MemoryMapping::Mapped {
                        cache: MemoryCache::Normal,
                        writable: *writable,
                        executable: *executable,
                    }
                );
            }
        }
    }

    #[test]
    fn loongson_uncached_runtime_aperture_only_preserves_uart0_reservation() {
        let aperture = MemoryDescriptor {
            ty: MemoryType::RUNTIME_SERVICES_DATA,
            att: MemoryAttribute::UNCACHEABLE | MemoryAttribute::RUNTIME,
            phys_start: 0x1000_0000,
            page_count: 0x1_0000,
            ..MemoryDescriptor::default()
        };
        let classify = |memory: MemoryDescriptor, pages: Range<usize>, retained| {
            classify_console_descriptors(core::iter::once(memory), |_, _| retained, &pages)
        };
        let uart_pages = 0x1fe0_0000..0x1fe0_1000;
        for capabilities in [
            MemoryAttribute::empty(),
            MemoryAttribute::EXECUTE_PROTECT
                | MemoryAttribute::READ_ONLY
                | MemoryAttribute::READ_PROTECT,
        ] {
            let memory = MemoryDescriptor {
                att: aperture.att | capabilities,
                ..aperture
            };
            assert_eq!(
                descriptors::runtime_memory_mapping(
                    memory.att,
                    is_device_descriptor(&memory),
                    false
                ),
                Ok(crate::mem::MemoryMapping::Mapped {
                    cache: crate::mem::MemoryCache::Device,
                    writable: true,
                    executable: false,
                }),
            );
            assert_eq!(
                classify(memory, uart_pages.clone(), false),
                ConsoleMemory::Reserved
            );
        }
        assert_eq!(
            classify(aperture, 0x1fe0_1000..0x1fe0_2000, false),
            ConsoleMemory::Protected
        );
        assert_eq!(
            classify(aperture, uart_pages.clone(), true),
            ConsoleMemory::Protected
        );
        for memory in [
            MemoryDescriptor {
                phys_start: 0x1000_1000,
                ..aperture
            },
            MemoryDescriptor {
                att: MemoryAttribute::WRITE_BACK | MemoryAttribute::RUNTIME,
                ..aperture
            },
            MemoryDescriptor {
                ty: MemoryType::RUNTIME_SERVICES_CODE,
                ..aperture
            },
        ] {
            assert_eq!(
                classify(memory, uart_pages.clone(), false),
                ConsoleMemory::Protected
            );
        }
    }

    #[test]
    fn raw_efi_owners_veto_uart_pages_before_memory_types_merge() {
        let mut firmware = SystemTable::default();
        let mut memory = MemoryDescriptor {
            phys_start: 0x2000,
            page_count: 1,
            ..MemoryDescriptor::default()
        };
        let pages = 0x2000..0x3000;
        let classify = |firmware: &mut SystemTable, memory: MemoryDescriptor| {
            let tables = unsafe { FirmwareTables::from_raw(core::ptr::NonNull::from(firmware)) };
            classify_console_descriptors(
                core::iter::once(memory),
                |_, entry| retains_firmware_storage(&tables, entry),
                &pages,
            )
        };
        assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Reserved);
        firmware.runtime_services = 0x2f00 as *mut _;
        assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Protected);
        firmware.runtime_services = 0x1ff0 as *mut _;
        assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Protected);
        memory.ty = MemoryType::MMIO;
        assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Protected);
        firmware.runtime_services = core::ptr::null_mut();
        assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Available);
        memory.att = MemoryAttribute::RUNTIME;
        assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Protected);
        memory.att = MemoryAttribute::empty();
        for ty in [
            MemoryType::RUNTIME_SERVICES_CODE,
            MemoryType::RUNTIME_SERVICES_DATA,
            MemoryType::ACPI_RECLAIM,
            MemoryType::ACPI_NON_VOLATILE,
            MemoryType::LOADER_DATA,
            MemoryType::BOOT_SERVICES_DATA,
        ] {
            memory.ty = ty;
            assert_eq!(classify(&mut firmware, memory), ConsoleMemory::Protected);
        }
    }
}

fn retains_firmware_storage(system: &FirmwareTables<'_>, memory: &MemoryDescriptor) -> bool {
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
