use core::{ops::Range, ptr::NonNull};

use uefi::boot::{MemoryAttribute, MemoryDescriptor, MemoryType};
use uefi_raw::table::{runtime::RuntimeServices, system::SystemTable};

use crate::{
    boot_cell::BootCell,
    consts::PAGE_SIZE,
    mem::{add_memory_descriptor, overlaps, page_size},
};

const STORAGE_BYTES: usize = super::EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY.div_ceil(8);

struct FirmwareOwnership<'a> {
    descriptors: &'a [MemoryDescriptor],
    retained_storage: [u8; STORAGE_BYTES],
}

static FIRMWARE_OWNERSHIP: BootCell<Option<FirmwareOwnership<'static>>> = BootCell::new(None);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleMemory {
    Available,
    /// A covering reservation that only the uncached DMW path may reuse.
    Reserved,
    Protected,
}

pub(super) fn setup_memory_map(system: NonNull<SystemTable>, mems: &'static [MemoryDescriptor]) {
    let mut retained_storage = [0; STORAGE_BYTES];
    for (index, memory) in mems.iter().enumerate() {
        let mut desc = match memory.ty {
            MemoryType::CONVENTIONAL
            | MemoryType::BOOT_SERVICES_CODE
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::LOADER_CODE
            | MemoryType::LOADER_DATA => crate::mem::MemoryDescriptor {
                physical_start: memory.phys_start as _,
                size_in_bytes: memory.page_count as usize * page_size(),
                memory_type: crate::mem::MemoryType::Free,
            },
            MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE => {
                crate::mem::MemoryDescriptor::new_aligned(
                    memory.phys_start as _,
                    memory.page_count as usize * page_size(),
                    crate::mem::MemoryType::Mmio,
                    PAGE_SIZE,
                )
            }
            _ => crate::mem::MemoryDescriptor::new_aligned(
                memory.phys_start as _,
                memory.page_count as usize * page_size(),
                crate::mem::MemoryType::Reserved,
                PAGE_SIZE,
            ),
        };
        // Config entries have no common payload size. Preserve their containing
        // firmware descriptors, including boot-services allocations, rather
        // than guessing a header length and freeing reachable trailing bytes.
        if retains_firmware_storage(system, memory) {
            retained_storage[index / 8] |= 1 << (index % 8);
            if desc.memory_type == crate::mem::MemoryType::Free {
                desc.memory_type = crate::mem::MemoryType::Reserved;
            }
        }
        add_memory_descriptor(desc).unwrap();
    }
    // SAFETY: EBS and UART selection run in order on the boot CPU. Neither
    // exposes a borrow of the ownership record to another execution context.
    unsafe {
        FIRMWARE_OWNERSHIP.update(|slot| {
            *slot = Some(FirmwareOwnership {
                descriptors: mems,
                retained_storage,
            });
        });
    }
}

pub(crate) fn console_memory(pages: &Range<usize>) -> Option<ConsoleMemory> {
    FIRMWARE_OWNERSHIP
        .as_ref()
        .map(|ownership| classify_console_memory(ownership, pages))
}

fn classify_console_memory(
    ownership: &FirmwareOwnership<'_>,
    pages: &Range<usize>,
) -> ConsoleMemory {
    let mut result = ConsoleMemory::Available;
    let mut intersects_descriptor = false;
    for (index, memory) in ownership.descriptors.iter().enumerate() {
        let start = memory.phys_start as usize;
        let end = memory.phys_start + memory.page_count * 4096;
        if memory.page_count == 0 || !overlaps(pages, &(start..end as usize)) {
            continue;
        }
        if ownership.retained_storage[index / 8] & (1 << (index % 8)) != 0
            || result == ConsoleMemory::Reserved
        {
            return ConsoleMemory::Protected;
        }
        let runtime = memory.att.contains(MemoryAttribute::RUNTIME);
        let reserved = memory.ty == MemoryType::RESERVED && !runtime;
        #[cfg(any(test, target_arch = "loongarch64"))]
        let reserved = reserved || is_uart_runtime_aperture(memory, pages);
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

#[cfg(any(test, target_arch = "loongarch64"))]
fn is_uart_runtime_aperture(memory: &MemoryDescriptor, pages: &Range<usize>) -> bool {
    // Loongson 3A6000 firmware describes the processor's uncached MISC
    // aperture (register manual, table 3-3) as RuntimeServicesData. The UART0
    // page is part of that hardware window. Keep the runtime descriptor and
    // access just UART0 through the existing uncached DMW.
    pages == &crate::entry::LOONGSON_UART0_PAGE
        && memory.ty == MemoryType::RUNTIME_SERVICES_DATA
        && memory.att == (MemoryAttribute::UNCACHEABLE | MemoryAttribute::RUNTIME)
        && memory.phys_start == 0x1000_0000
        && memory.page_count == 0x1_0000
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let mut retained_storage = [0; STORAGE_BYTES];
            retained_storage[0] = u8::from(retained);
            classify_console_memory(
                &FirmwareOwnership {
                    descriptors: &[memory],
                    retained_storage,
                },
                &pages,
            )
        };
        let uart_pages = 0x1fe0_0000..0x1fe0_1000;
        assert_eq!(
            classify(aperture, uart_pages.clone(), false),
            ConsoleMemory::Reserved
        );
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
        let classify = |firmware: &mut SystemTable, memory: MemoryDescriptor| {
            let mut retained_storage = [0; STORAGE_BYTES];
            retained_storage[0] =
                u8::from(retains_firmware_storage(NonNull::from(firmware), &memory));
            classify_console_memory(
                &FirmwareOwnership {
                    descriptors: &[memory],
                    retained_storage,
                },
                &(0x2000..0x3000),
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

fn retains_firmware_storage(system: NonNull<SystemTable>, memory: &MemoryDescriptor) -> bool {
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
        address != 0 && physical < memory_end && memory.phys_start < end
    };
    let contains = |address: usize| overlaps(address, 1);
    if overlaps(
        system.as_ptr() as usize,
        core::mem::size_of::<uefi_raw::table::system::SystemTable>(),
    ) {
        return true;
    }
    // SAFETY: this is the installed firmware table, retained after EBS; only
    // storage pointers are inspected and no firmware function is called.
    let system = unsafe { system.as_ref() };
    if contains(system.firmware_vendor as usize)
        || overlaps(
            system.runtime_services as usize,
            core::mem::size_of::<RuntimeServices>(),
        )
    {
        return true;
    }
    let table_bytes = system
        .number_of_configuration_table_entries
        .checked_mul(core::mem::size_of::<
            uefi_raw::table::configuration::ConfigurationTable,
        >())
        .expect("EFI configuration array overflows");
    if overlaps(system.configuration_table as usize, table_bytes) {
        return true;
    }
    // SAFETY: EFI owns this table array. Its full backing is retained above and
    // it remains readable while this final firmware map is copied.
    if system.number_of_configuration_table_entries == 0 {
        return false;
    }
    assert!(
        !system.configuration_table.is_null(),
        "invalid EFI configuration table"
    );
    let entries = unsafe {
        core::slice::from_raw_parts(
            system.configuration_table,
            system.number_of_configuration_table_entries,
        )
    };
    entries.iter().any(|entry| {
        let address = entry.vendor_table as usize;
        if address == 0 {
            return false;
        }
        let bytes = if entry.vendor_guid == super::FDT_TABLE_GUID {
            let pointer = crate::mem::phys_to_virt(normalize(address) as usize);
            // SAFETY: EFI supplies the trusted FDT allocation; entry discovery
            // already validates its header before EBS. Keep its entire extent,
            // even if firmware splits its backing into multiple descriptors.
            unsafe { fdt_raw::Header::from_ptr(pointer) }
                .map_or(1, |header| header.totalsize as usize)
        } else if entry.vendor_guid == crate::handoff::protocol::HANDOFF_GUID {
            core::mem::size_of::<crate::handoff::protocol::HandoffRecord>()
        } else {
            // Other table formats define their own persistent memory types.
            // Runtime, ACPI and NVS descriptors remain reserved independently;
            // additionally retain the descriptor containing every opaque root.
            1
        };
        overlaps(address, bytes)
    })
}
