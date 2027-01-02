//! Kernel address policy for retained EFI runtime services.

use core::{
    ops::Range,
    ptr::{NonNull, addr_of_mut},
};

use efi_boot::FirmwareRuntimeContext;
use ranges_ext::RangeOp;
use uefi::{Status, boot::MemoryDescriptor};
use uefi_raw::table::system::SystemTable;

use super::exit::{EXIT_BOOT_MEMORY_MAP_BUFFER, ExitBootMemoryMap};
use crate::{
    boot_cell::BootCell,
    mem::{__io, __va},
};

static EFI_RUNTIME_TABLE: BootCell<usize> = BootCell::new(0);

pub(crate) fn system_table() -> Option<NonNull<SystemTable>> {
    NonNull::new(*EFI_RUNTIME_TABLE as *mut SystemTable)
}

pub(crate) fn publish_runtime_table(system: NonNull<SystemTable>) {
    // SAFETY: the boot CPU publishes the retained mapping once, before SMP.
    unsafe { EFI_RUNTIME_TABLE.update(|slot| *slot = system.as_ptr() as usize) };
}

#[cfg(target_arch = "x86_64")]
fn efi_noruntime(value: Option<&str>) -> bool {
    value == Some("noruntime")
}

/// Reports whether this boot retains EFI runtime services and publishes the
/// runtime table after ExitBootServices. On x86_64, an exact `efi=noruntime`
/// command-line value disables conversion and publication for this boot only;
/// runtime memory ranges remain reserved and validated.
pub(crate) fn runtime_services_enabled() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        !efi_noruntime(crate::cmdline::var("efi"))
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        true
    }
}

#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn physical_runtime_table(firmware: FirmwareRuntimeContext) -> NonNull<SystemTable> {
    NonNull::new(firmware.system_table_address() as *mut SystemTable)
        .expect("missing EFI runtime table")
}

pub(crate) fn set_virtual_address_map(
    firmware: FirmwareRuntimeContext,
    mem_map: ExitBootMemoryMap,
) -> NonNull<SystemTable> {
    // Compact the original map in place, retaining
    // the firmware's descriptor stride, version, and trailing descriptor bytes.
    // SAFETY: the boot CPU still owns the raw buffer and the validated view is gone.
    let buffer = unsafe { (&mut *addr_of_mut!(EXIT_BOOT_MEMORY_MAP_BUFFER)).as_mut_bytes() };
    let size = efi_boot::runtime::compact_virtual_map(
        &mut buffer[..mem_map.len],
        mem_map.desc_size,
        runtime_virtual_base,
    )
    .expect("invalid EFI runtime descriptor buffer");
    let system = firmware.system_table_address();
    // SAFETY: the firmware table is still mapped for this transition. The
    // compacted final map uses the addresses selected for its retained ranges.
    let result = unsafe {
        firmware.set_virtual_address_map(
            &mut buffer[..size],
            mem_map.desc_size,
            mem_map.desc_version,
        )
    };
    if let Err((firmware, status)) = result {
        firmware.reset(status);
    }
    #[cfg(target_arch = "loongarch64")]
    {
        let system = NonNull::new(system as *mut SystemTable).expect("missing EFI runtime table");
        // SAFETY: the LoongArch continuation already installed its DMWs.
        // Conversion succeeded and no runtime consumer can access the table
        // until this boot CPU publishes it.
        unsafe { crate::arch::efi::normalize_runtime_system_table(system) }
    }
    #[cfg(not(target_arch = "loongarch64"))]
    NonNull::new(__va(system).cast::<SystemTable>()).expect("missing EFI runtime table")
}

// Use the same final alias during validation and SetVirtualAddressMap.
// Physical mode is selected only for a flat direct map.
fn runtime_address(addressing: RuntimeAddressing, physical: usize, device: bool) -> Option<usize> {
    match addressing {
        #[cfg(any(target_arch = "riscv64", test))]
        RuntimeAddressing::Physical => return Some(physical),
        RuntimeAddressing::Virtual => {}
    }
    let offset = if device { __io(0) } else { __va(0) } as usize;
    offset.checked_add(physical)
}

fn runtime_virtual_base(entry: &MemoryDescriptor) -> u64 {
    runtime_address(
        RuntimeAddressing::Virtual,
        entry.phys_start as usize,
        super::memmap::is_device_descriptor(entry),
    )
    .expect("preflight validated the runtime address") as u64
}

#[cfg(test)]
mod tests {
    use uefi::boot::{MemoryAttribute, MemoryType};

    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn efi_noruntime_requires_an_exact_value() {
        assert!(efi_noruntime(Some("noruntime")));
        for value in [None, Some(""), Some("runtime"), Some("NORUNTIME")] {
            assert!(!efi_noruntime(value));
        }
    }

    #[test]
    fn virtual_address_map_accepts_more_than_32_filtered_descriptors() {
        const DESCRIPTOR_SIZE: usize = size_of::<MemoryDescriptor>() + 8;
        let mut entries = [MemoryDescriptor::default(); 45];
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.phys_start = 0x1000 * (index as u64 + 1);
            entry.page_count = index as u64 + 1;
            entry.ty = match index {
                3 => MemoryType::LOADER_DATA,
                11 => MemoryType::CONVENTIONAL,
                23 => MemoryType::MMIO_PORT_SPACE,
                31 => MemoryType::ACPI_RECLAIM,
                39 => MemoryType::RESERVED,
                0..=15 => MemoryType::RUNTIME_SERVICES_CODE,
                16..=31 => MemoryType::RUNTIME_SERVICES_DATA,
                32..=38 => MemoryType::MMIO,
                40..=42 => MemoryType::RUNTIME_SERVICES_CODE,
                43..=44 => MemoryType::RUNTIME_SERVICES_DATA,
                _ => unreachable!(),
            };
            if matches!(
                entry.ty,
                MemoryType::RUNTIME_SERVICES_CODE
                    | MemoryType::RUNTIME_SERVICES_DATA
                    | MemoryType::MMIO
            ) {
                entry.att = MemoryAttribute::RUNTIME;
            }
        }
        // Memory types and runtime ownership are independent.
        entries[0].att = MemoryAttribute::empty();
        entries[23].att = MemoryAttribute::RUNTIME;
        let mut raw_map = [0u8; 45 * DESCRIPTOR_SIZE];
        let mut selected_indices = [0usize; 40];
        let mut selected_count = 0;
        let mut source_markers = [0u8; 45];
        for (index, entry) in entries.iter().enumerate() {
            let offset = index * DESCRIPTOR_SIZE;
            let destination =
                unsafe { raw_map.as_mut_ptr().add(offset).cast::<MemoryDescriptor>() };
            unsafe { destination.write_unaligned(*entry) };
            let marker = 0x40u8.wrapping_add(index as u8);
            raw_map[offset + DESCRIPTOR_SIZE - 1] = marker;
            source_markers[index] = marker;
            if entry.att.contains(MemoryAttribute::RUNTIME) {
                selected_indices[selected_count] = index;
                selected_count += 1;
            }
        }
        assert_eq!(selected_count, 40);

        let mapped_size = efi_boot::runtime::compact_virtual_map(
            &mut raw_map,
            DESCRIPTOR_SIZE,
            runtime_virtual_base,
        )
        .unwrap();

        assert_eq!(mapped_size, 40 * DESCRIPTOR_SIZE);
        for (output_index, source_index) in selected_indices.into_iter().enumerate() {
            let source = &entries[source_index];
            let offset = output_index * DESCRIPTOR_SIZE;
            let mapped = unsafe {
                raw_map
                    .as_ptr()
                    .add(offset)
                    .cast::<MemoryDescriptor>()
                    .read_unaligned()
            };
            assert_eq!(mapped.ty, source.ty);
            assert_eq!(mapped.phys_start, source.phys_start);
            assert_eq!(mapped.page_count, source.page_count);
            let expected: u64 = match source.ty {
                MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE => {
                    __io(source.phys_start as _) as usize as u64
                }
                _ => __va(source.phys_start as _) as usize as u64,
            };
            assert_eq!(mapped.virt_start, expected);
            assert_eq!(
                raw_map[offset + DESCRIPTOR_SIZE - 1],
                source_markers[source_index]
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RuntimeAddressing {
    #[cfg(any(target_arch = "riscv64", test))]
    Physical,
    Virtual,
}

#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn runtime_addressing(
    supports_conversion: bool,
    identity_available: bool,
) -> core::result::Result<RuntimeAddressing, Status> {
    if identity_available {
        Ok(RuntimeAddressing::Physical)
    } else if supports_conversion {
        Ok(RuntimeAddressing::Virtual)
    } else {
        Err(Status::UNSUPPORTED)
    }
}

/// Validate the final candidate after all ownership changes and no-map
/// exclusions. A table can span multiple descriptors, including MAT splits.
pub(crate) fn validate_runtime_memory(
    map: &[crate::mem::MemoryDescriptor],
    entries: impl Iterator<Item = MemoryDescriptor>,
    [system, vendor, runtime, config]: [Range<usize>; 4],
    addressing: RuntimeAddressing,
    maps_range: impl Fn(usize, Range<usize>, crate::mem::MemoryMapping) -> bool,
) -> Result<(), Status> {
    use uefi::boot::MemoryAttribute;

    use crate::mem::{MemoryCache, MemoryType};

    let check = |range: Range<usize>, device: bool, require_runtime: bool| {
        let mut cursor = range.start;
        let first = map.partition_point(|region| region.range().end <= cursor);
        for region in &map[first..] {
            if region.physical_start > cursor
                || !(region.memory_type == MemoryType::FirmwareRuntime
                    || !require_runtime && region.memory_type == MemoryType::Reserved)
                || !region
                    .mapping
                    .cache()
                    .is_some_and(|cache| (cache == MemoryCache::Device) == device)
            {
                break;
            }
            // MAT may split a firmware descriptor into differently protected leaves.
            let end = region.range().end.min(range.end);
            let va = runtime_address(addressing, cursor, device).ok_or(Status::UNSUPPORTED)?;
            if va.checked_add(end - cursor).is_none()
                || !maps_range(va, cursor..end, region.mapping)
            {
                return Err(Status::UNSUPPORTED);
            }
            cursor = end;
            if cursor == range.end {
                return Ok(());
            }
        }
        Err(Status::COMPROMISED_DATA)
    };

    if system.is_empty() || runtime.is_empty() {
        return Err(Status::COMPROMISED_DATA);
    }
    // Check the configuration array itself, not every object it points to.
    // In particular, the kernel copies the source FDT before switching roots.
    // SetVirtualAddressMap only converts pointers into runtime descriptors.
    // LoongArch explicitly rebinds the table pointer to the kernel DMW.
    let convert_runtime =
        !cfg!(target_arch = "loongarch64") && addressing == RuntimeAddressing::Virtual;
    for (table, require_runtime) in [
        (system, false),
        (vendor, false),
        (runtime, convert_runtime),
        (config, false),
    ] {
        if table.is_empty() {
            continue;
        }
        #[cfg(target_arch = "loongarch64")]
        let start = crate::arch::efi::physical_alias(table.start).ok_or(Status::UNSUPPORTED)?;
        #[cfg(not(target_arch = "loongarch64"))]
        let start = table.start;
        let end = start
            .checked_add(table.len())
            .ok_or(Status::COMPROMISED_DATA)?;
        check(start..end, false, require_runtime)?;
    }
    for entry in entries.filter(|entry| entry.att.contains(MemoryAttribute::RUNTIME)) {
        let end = entry
            .page_count
            .checked_mul(4096)
            .and_then(|size| entry.phys_start.checked_add(size))
            .ok_or(Status::COMPROMISED_DATA)?;
        check(
            entry.phys_start as usize..end as usize,
            crate::source::efi::memmap::is_device_descriptor(&entry),
            true,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod addressing_tests {
    use uefi::{
        boot::{MemoryAttribute, MemoryType},
        table::cfg::ConfigTableEntry,
    };

    use super::*;

    #[test]
    fn runtime_addressing_preserves_identity_or_rejects_missing_conversion() {
        use uefi_raw::table::{
            configuration::ConfigurationTable,
            rt_properties::{RtPropertiesTable, RtSupported},
        };

        use crate::mem::{MemoryDescriptor as Region, MemoryMap, MemoryType as Kind};

        let mut properties = RtPropertiesTable {
            version: RtPropertiesTable::VERSION,
            length: size_of::<RtPropertiesTable>() as u16,
            runtime_services_supported: RtSupported::empty(),
        };
        let table = ConfigTableEntry {
            guid: ConfigurationTable::RT_PROPERTIES_GUID,
            address: (&raw mut properties).cast(),
        };
        // SAFETY: the configuration table points into the live test fixture.
        let supported = || unsafe {
            efi_boot::runtime::supports_virtual_address_map(core::slice::from_ref(&table))
        };
        assert_eq!(supported(), Ok(false));
        let mut map = MemoryMap::new();
        for (range, kind) in [
            (0x1000..0x2000, Kind::Reserved),
            (0x2000..0x3000, Kind::FirmwareRuntime),
            (0x3000..0x4000, Kind::FirmwareRuntime),
            (0x4000..0x5000, Kind::Reserved),
        ] {
            map.push(Region::new_with_range(range, kind)).unwrap();
        }
        let entry = MemoryDescriptor {
            phys_start: 0x2000,
            page_count: 1,
            att: MemoryAttribute::RUNTIME,
            ..Default::default()
        };
        let retained = [0x1000..0x1080, 0..0, 0x2ff0..0x3070, 0x4000..0x4020];
        let check = |map: &MemoryMap, entry| {
            validate_runtime_memory(
                map,
                core::iter::once(entry),
                retained.clone(),
                RuntimeAddressing::Virtual,
                |va, pa, mapping| match mapping.cache() {
                    Some(crate::mem::MemoryCache::Device) => va == __io(pa.start) as usize,
                    Some(crate::mem::MemoryCache::Normal) => va == __va(pa.start) as usize,
                    _ => false,
                },
            )
        };
        assert_eq!(check(&map, entry), Ok(()));
        let missing_alias = |_, pa: Range<usize>, _| pa.start != 0x3000;
        assert_eq!(
            validate_runtime_memory(
                &map,
                core::iter::once(entry),
                retained.clone(),
                RuntimeAddressing::Virtual,
                missing_alias
            ),
            Err(Status::UNSUPPORTED)
        );
        let mut missing = map.clone();
        missing.remove(2);
        assert_eq!(check(&missing, entry), Err(Status::COMPROMISED_DATA));
        // Only the second page of the retained runtime table is excluded.
        for range in [
            0x3000..0x4000,
            0x1000..0x2000,
            0x2000..0x3000,
            0x4000..0x5000,
        ] {
            let mut guard = crate::mem::NoMapRegions::default();
            guard.insert(range).unwrap();
            let mut excluded = map.clone();
            guard.apply(&mut excluded).unwrap();
            assert_eq!(check(&excluded, entry), Err(Status::COMPROMISED_DATA));
        }
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(
                runtime_address(RuntimeAddressing::Virtual, 0x1000, false),
                Some(0xffff_8000_0000_1000)
            );
            let mut unconverted = map.clone();
            unconverted[2].memory_type = Kind::Reserved;
            assert_eq!(check(&unconverted, entry), Err(Status::COMPROMISED_DATA));
            assert_eq!(
                validate_runtime_memory(
                    &unconverted,
                    core::iter::once(entry),
                    retained.clone(),
                    RuntimeAddressing::Physical,
                    |va, pa, _| va == pa.start
                ),
                Ok(())
            );
        }
        let device = MemoryDescriptor {
            ty: MemoryType::MMIO,
            phys_start: 0x8000,
            ..entry
        };
        assert_eq!(check(&map, device), Err(Status::COMPROMISED_DATA));
        let mut io = Region::new_with_range(0x8000..0x9000, Kind::Mmio);
        io.memory_type = Kind::FirmwareRuntime;
        map.push(io).unwrap();
        assert_eq!(check(&map, device), Ok(()));
        let mut guard = crate::mem::NoMapRegions::default();
        guard.insert(0x8000..0x9000).unwrap();
        guard.apply(&mut map).unwrap();
        assert_eq!(check(&map, device), Err(Status::COMPROMISED_DATA));
        assert_eq!(
            runtime_addressing(false, true),
            Ok(RuntimeAddressing::Physical)
        );
        assert_eq!(runtime_addressing(false, false), Err(Status::UNSUPPORTED));
        assert_eq!(
            runtime_addressing(true, false),
            Ok(RuntimeAddressing::Virtual)
        );
    }
}
