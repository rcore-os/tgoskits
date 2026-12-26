//! Kernel policy over validated EFI memory descriptors.

use uefi::boot::MemoryDescriptor;

pub(crate) fn is_device_descriptor(entry: &MemoryDescriptor) -> bool {
    use uefi::boot::MemoryType;
    #[cfg(any(target_arch = "loongarch64", test))]
    if crate::loongson::is_misc_aperture(entry) {
        return true;
    }
    matches!(entry.ty, MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE)
}

/// Selects a runtime cache mode and the access policy for memory without a MAT entry.
pub(super) fn runtime_memory_mapping(
    attributes: uefi::boot::MemoryAttribute,
    device: bool,
    explicit_uncached_ram: bool,
) -> Result<crate::mem::MemoryMapping, uefi::Status> {
    use uefi::{Status, boot::MemoryAttribute as Attr};

    use crate::mem::{MemoryCache, MemoryMapping};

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

pub(super) fn covers_initramfs_ram(
    descriptors: impl Iterator<Item = MemoryDescriptor> + Clone,
    range: &core::ops::Range<usize>,
) -> bool {
    use uefi::boot::MemoryType;

    covers_non_runtime(
        descriptors.filter(|entry| {
            matches!(
                entry.ty,
                MemoryType::LOADER_DATA
                    | MemoryType::BOOT_SERVICES_DATA
                    | MemoryType::CONVENTIONAL
                    | MemoryType::ACPI_RECLAIM
            )
        }),
        range,
    )
}

pub(crate) fn covers_loader_data(
    descriptors: impl Iterator<Item = MemoryDescriptor> + Clone,
    range: &core::ops::Range<usize>,
) -> bool {
    covers_non_runtime(
        descriptors.filter(|entry| entry.ty == uefi::boot::MemoryType::LOADER_DATA),
        range,
    )
}

fn covers_non_runtime(
    descriptors: impl Iterator<Item = MemoryDescriptor> + Clone,
    range: &core::ops::Range<usize>,
) -> bool {
    use uefi::boot::MemoryAttribute;

    let mut cursor = range.start as u64;
    while cursor < range.end as u64 {
        // A contiguous allocation can span descriptors with different
        // attributes. GetMemoryMap need not order them by physical address.
        let next = descriptors
            .clone()
            .filter(|entry| {
                !entry.att.contains(MemoryAttribute::RUNTIME) && entry.phys_start <= cursor
            })
            .filter_map(|entry| {
                entry
                    .page_count
                    .checked_mul(uefi_raw::table::boot::PAGE_SIZE as u64)?
                    .checked_add(entry.phys_start)
            })
            .filter(|end| *end > cursor)
            .max();
        let Some(next) = next else {
            return false;
        };
        cursor = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use uefi::{
        Status,
        boot::{MemoryAttribute as Attr, MemoryDescriptor, MemoryType as EfiType},
    };

    use super::{covers_loader_data, runtime_memory_mapping};
    use crate::mem::{MemoryCache, MemoryMapping};

    #[test]
    fn staged_initramfs_accepts_contiguous_loader_data_with_distinct_attributes() {
        let first = MemoryDescriptor {
            ty: EfiType::LOADER_DATA,
            phys_start: 0x2000,
            page_count: 1,
            att: Attr::WRITE_BACK,
            ..MemoryDescriptor::default()
        };
        let mut second = MemoryDescriptor {
            phys_start: 0x3000,
            att: Attr::WRITE_BACK | Attr::UNCACHEABLE,
            ..first
        };
        let full_archive = 0x2000..0x4000;
        assert!(covers_loader_data(
            [second, first].into_iter(),
            &full_archive
        ));

        second.att |= Attr::RUNTIME;
        assert!(!covers_loader_data(
            [first, second].into_iter(),
            &full_archive
        ));
        second.att.remove(Attr::RUNTIME);
        second.phys_start = 0x4000;
        assert!(!covers_loader_data(
            [first, second].into_iter(),
            &full_archive
        ));
    }

    #[test]
    fn runtime_mappings_use_an_advertised_cache_mode() {
        let uc = Attr::RUNTIME | Attr::UNCACHEABLE;
        let wb_or_uc = uc | Attr::WRITE_BACK | Attr::WRITE_THROUGH | Attr::WRITE_COMBINE;
        assert_eq!(
            runtime_memory_mapping(wb_or_uc, false, true),
            Ok(MemoryMapping::Mapped {
                cache: MemoryCache::Normal,
                writable: true,
                executable: true
            })
        );
        assert_eq!(
            runtime_memory_mapping(uc, false, true),
            Ok(MemoryMapping::Mapped {
                cache: MemoryCache::Uncached,
                writable: true,
                executable: true
            })
        );
        assert_eq!(
            runtime_memory_mapping(uc | Attr::READ_ONLY | Attr::READ_PROTECT, true, false),
            Ok(MemoryMapping::Mapped {
                cache: MemoryCache::Device,
                writable: true,
                executable: false
            })
        );
        assert_eq!(
            runtime_memory_mapping(Attr::RUNTIME | Attr::WRITE_PROTECT, false, true),
            Err(Status::UNSUPPORTED)
        );
        assert_eq!(
            runtime_memory_mapping(uc, false, false),
            Err(Status::UNSUPPORTED)
        );
        assert_eq!(
            runtime_memory_mapping(Attr::RUNTIME | Attr::WRITE_THROUGH, false, true),
            Err(Status::UNSUPPORTED)
        );
        assert_eq!(
            runtime_memory_mapping(Attr::RUNTIME | Attr::WRITE_COMBINE, true, true),
            Err(Status::UNSUPPORTED)
        );
    }
}
