//! Post-EBS x86_64 handoff under the loader's identity mapping.
use crate::{
    acpi, boot_payload,
    boot_resources::PhysicalRange,
    cmdline, entry,
    handoff::{
        memory::BootMap,
        protocol::{FirmwareDisplay, HandoffRecord, memory_kind},
    },
};

/// # Safety
/// The boot CPU runs once with the record and firmware tables mapped as
/// required by `x86_64_warm_entry_rust`, before any consumers.
pub(crate) unsafe fn receive(
    pointer: *const HandoffRecord,
    rsdp: usize,
    info: &entry::PrimaryCpuInitInfo,
) -> BootMap {
    let image = info.kernel_start.as_usize()..info.kernel_end.as_usize();
    // SAFETY: the loader keeps the inherited data readable and immutable.
    let validated = unsafe { validate(pointer, rsdp, image) }.unwrap_or_else(|reason| {
        entry::abort_boot(format_args!("rejected x86_64 warm boot: {reason}"))
    });
    // SAFETY: the boot CPU has exclusive access until publication.
    unsafe { publish(&validated) };
    validated.map
}

struct Validated<'a> {
    record: &'a HandoffRecord,
    map: BootMap,
    rsdp: usize,
    cmdline: &'a str,
}

/// # Safety
/// A non-null record must satisfy `HandoffRecord::from_ptr` for 'a. Reserved
/// ACPI tables must remain readable through the identity mapping.
unsafe fn validate<'a>(
    pointer: *const HandoffRecord,
    rsdp: usize,
    image: core::ops::Range<usize>,
) -> Result<Validated<'a>, &'static str> {
    // SAFETY: the protocol reader rejects null before reading the header.
    let (record, cmdline, map) =
        unsafe { HandoffRecord::from_ptr_with_map(pointer) }.map_err(|_| "invalid record")?;
    if !record.boot_services_exited() {
        return Err("boot services have not exited");
    }
    if record.resource_count != 0 {
        return Err("boot resources are unsupported");
    }
    if record.display != FirmwareDisplay::default() {
        return Err("inherited display is unsupported");
    }
    if record.image.start != image.start as u64 || record.image.end() != Some(image.end as u64) {
        return Err("target image range mismatch");
    }
    let map = map.ok_or("invalid receiver memory map")?;
    let storage = PhysicalRange::new(pointer as u64, size_of::<HandoffRecord>() as u64);
    if !record.transition_storage(&map, storage) {
        return Err("record is not protected through takeover");
    }
    let reserved = |addr: usize, len: usize| {
        let range = PhysicalRange::new(addr as u64, len as u64);
        addr != 0
            && range.valid()
            && map.contains_kind(range.start, range.len, memory_kind::RESERVED)
    };
    // SAFETY: the loader retains the reserved firmware pages.
    unsafe { acpi::validate_warm_acpi(rsdp, reserved) }.ok_or("invalid ACPI 2.0 RSDP or XSDT")?;
    Ok(Validated {
        record,
        map,
        rsdp,
        cmdline,
    })
}

/// # Safety
/// Publish once on the boot CPU before any readers.
unsafe fn publish(validated: &Validated<'_>) {
    let record = validated.record;
    // SAFETY: exclusive early boot access, with no inherited resource pools.
    unsafe {
        super::remember(record.metadata());
        super::register(&[]);
    }
    acpi::set_rsdp(validated.rsdp as *const core::ffi::c_void);
    cmdline::set_cmdline(validated.cmdline);
    if record.archive.len != 0 {
        let end = record.archive.end().expect("validated archive range");
        boot_payload::stage_uefi(record.archive.start as usize, end as usize);
    }
}

pub(super) fn protect_low_ram(map: &mut crate::mem::MemoryMap) {
    use crate::mem::{MemoryDescriptor, MemoryType};

    let original = map.len();
    crate::mem::clip_memory_type(
        map,
        MemoryType::BootReclaimable,
        MemoryDescriptor::new_with_range(0..crate::arch::LOW_RAM.end, MemoryType::Reserved),
    )
    .expect("no room to split low RAM");
    if map.len() != original {
        map.sort_unstable_by_key(|r| r.physical_start);
    }
}

#[cfg(test)]
mod tests {
    use memory_kind::{BOOT_DATA, MMIO, RESERVED};

    use super::*;
    use crate::{
        boot_resources::{AllocationSnapshot, ResourceSnapshot},
        handoff::{ApplicationMetadata, HandoffSpec, protocol::MemoryRegion, received},
    };

    const IMAGE: core::ops::Range<usize> = 0x200000..0x201000;

    fn assert_unpublished() {
        assert!(received::metadata().is_none());
        assert!(!received::has_pending_takeover());
        assert!(acpi::rsdp_addr_phys().is_none());
        assert!(!cmdline::has_handoff_cmdline());
    }

    #[test]
    fn validates_before_publishing() {
        #[repr(C, align(4096))]
        struct Tables([u8; 36], [u8; 44], [u8; 44]);
        let mut tables = Tables([0; 36], [0; 44], [0; 44]);
        acpi::init_test_tables(&mut tables.0, &mut tables.1, &mut tables.2);
        let reject = |tables: &Tables, pointer: *const HandoffRecord, image, reason| {
            // SAFETY: each case supplies null or a live record and retained stack tables.
            assert_eq!(
                unsafe { validate(pointer, tables.0.as_ptr() as usize, image) }.err(),
                Some(reason)
            );
            assert_unpublished();
        };
        reject(&tables, core::ptr::null(), IMAGE, "invalid record");
        let mut record = HandoffRecord::empty();
        reject(&tables, &record, IMAGE, "invalid record");
        let image = PhysicalRange::new(IMAGE.start as u64, IMAGE.len() as u64);
        let spec = HandoffSpec {
            image,
            cmdline: None,
            initramfs: None,
            metadata: None,
            preserve: &[],
        };
        let firmware = HandoffRecord::for_firmware(spec).unwrap();
        reject(&tables, &firmware, IMAGE, "boot services have not exited");

        let region = MemoryRegion::new;
        record.image = image;
        record.caller_image = PhysicalRange::new(0x300000, 4096);
        record.set_cmdline("console=ttyS0").unwrap();
        record
            .set_metadata(ApplicationMetadata {
                id: [1; 16],
                version: 1,
                bytes: b"test",
            })
            .unwrap();
        record.allocations[0] = AllocationSnapshot {
            resource_id: 1,
            range: image,
        };
        record.allocation_count = 1;
        record.memory_map[0] = region(image.start, image.len, BOOT_DATA);
        record.memory_map_len = 1;
        record.resources[0] = ResourceSnapshot {
            id: 1,
            range: image,
            initialized: 0,
        };
        record.resource_count = 1;
        reject(&tables, &record, IMAGE, "boot resources are unsupported");
        record.resource_count = 0;
        let wrong_image = IMAGE.start..IMAGE.end + 4096;
        reject(&tables, &record, wrong_image, "target image range mismatch");
        let unprotected = "record is not protected through takeover";
        reject(&tables, &record, IMAGE, unprotected);

        let archive = PhysicalRange::new(0x400000, 4096);
        record.archive = archive;
        record.allocations[1] = AllocationSnapshot {
            resource_id: 1,
            range: archive,
        };
        record.allocation_count = 2;
        record.memory_map[1] = region(archive.start, archive.len, BOOT_DATA);

        let start = core::ptr::from_ref(&record) as usize;
        let base = start & !4095;
        let end = (start + size_of::<HandoffRecord>()).next_multiple_of(4096);
        record.memory_map[2] = region(base as u64, (end - base) as u64, RESERVED);
        record.memory_map_len = 3;
        reject(&tables, &record, IMAGE, "invalid ACPI 2.0 RSDP or XSDT");
        record.memory_map[3] = region(tables.0.as_ptr() as u64, 4096, RESERVED);
        record.memory_map[4] = region(0x500000, 4096, MMIO);
        record.memory_map_len = 5;
        record.display = FirmwareDisplay {
            base: 0x500000,
            length: 4096,
            width: 32,
            height: 32,
            stride: 128,
            fourcc: rdif_image_core::FourCc::XRGB8888.0,
        };
        reject(&tables, &record, IMAGE, "inherited display is unsupported");
        record.display = FirmwareDisplay::default();
        // SAFETY: both fixtures remain in place until validation finishes.
        let valid = unsafe { validate(&record, tables.0.as_ptr() as usize, IMAGE) }.unwrap();
        assert!(core::ptr::eq(valid.record, &record));
        assert_eq!(valid.record.archive, archive);
        assert_eq!(valid.cmdline, "console=ttyS0");
        assert!(valid.map.contains_kind(image.start, image.len, BOOT_DATA));
        assert_unpublished();

        record.memory_map[2].kind = memory_kind::RECLAIMABLE;
        // SAFETY: only the ownership classification changed.
        assert!(unsafe { validate(&record, tables.0.as_ptr() as usize, IMAGE) }.is_ok());
        assert_unpublished();
        for kind in [memory_kind::FREE, memory_kind::KIMAGE] {
            record.memory_map[2].kind = kind;
            reject(&tables, &record, IMAGE, unprotected);
        }

        record.memory_map[2].kind = memory_kind::RECLAIMABLE;
        tables.2[4..8].copy_from_slice(&4096u32.to_le_bytes());
        reject(&tables, &record, IMAGE, "invalid ACPI 2.0 RSDP or XSDT");

        // FADT in RESERVED pointing to a DSDT whose tail spills into RECLAIMABLE must fail
        // before publishing any global boot state.
        #[repr(C, align(4096))]
        struct Indirect {
            rsdp: [u8; 36],
            xsdt: [u8; 44],
            fadt: [u8; core::mem::size_of::<::acpi::sdt::fadt::Fadt>()],
            _pad: [u8; 4096 - 36 - 44 - core::mem::size_of::<::acpi::sdt::fadt::Fadt>() - 40],
            dsdt: [u8; 64],
        }
        let mut t = Indirect {
            rsdp: [0; 36],
            xsdt: [0; 44],
            fadt: [0; core::mem::size_of::<::acpi::sdt::fadt::Fadt>()],
            _pad: [0; 4096 - 36 - 44 - core::mem::size_of::<::acpi::sdt::fadt::Fadt>() - 40],
            dsdt: [0; 64],
        };
        t.dsdt[..4].copy_from_slice(b"DSDT");
        t.dsdt[4..8].copy_from_slice(&64u32.to_le_bytes());
        let (dsdt_addr, fadt_addr, xsdt_addr) = (
            t.dsdt.as_ptr() as u64,
            t.fadt.as_ptr() as u64,
            t.xsdt.as_ptr() as u64,
        );
        acpi::init_test_fadt(&mut t.fadt, 2, 0, dsdt_addr, 0, 0);
        acpi::init_test_rsdp_xsdt(&mut t.rsdp, &mut t.xsdt, xsdt_addr, fadt_addr);
        let page0 = t.rsdp.as_ptr() as u64;
        record.memory_map[3] = region(page0, 4096, RESERVED);
        record.memory_map[4] = region(page0 + 4096, 4096, memory_kind::RECLAIMABLE);
        record.memory_map_len = 5;
        // SAFETY: both pages back `t`, while only page0 is RESERVED.
        assert_eq!(
            unsafe { validate(&record, t.rsdp.as_ptr() as usize, IMAGE) }.err(),
            Some("invalid ACPI 2.0 RSDP or XSDT")
        );
        assert_unpublished();
        record.memory_map[4].kind = RESERVED;
        // SAFETY: both pages are now RESERVED and back `t`.
        assert!(unsafe { validate(&record, t.rsdp.as_ptr() as usize, IMAGE) }.is_ok());
        assert_unpublished();
    }

    #[test]
    fn takeover_preserves_low_ram() {
        use crate::mem::{
            MemoryCache, MemoryDescriptor, MemoryMap, MemoryMapping,
            MemoryType::{BootReclaimable, Free, Reserved},
        };

        let custom = MemoryMapping::Mapped {
            cache: MemoryCache::Normal,
            writable: false,
            executable: false,
        };
        let mut map = MemoryMap::new();
        let region = MemoryDescriptor::new_with_range;
        map.push(region(0..0x1000, BootReclaimable)).unwrap();
        let mut straddling = region(0x1ff000..0x201000, BootReclaimable);
        straddling.mapping = custom;
        map.push(straddling).unwrap();
        map.push(region(0x300000..0x302000, BootReclaimable))
            .unwrap();

        let mut expected_clipped = region(0x200000..0x201000, BootReclaimable);
        expected_clipped.mapping = custom;
        let mut clipped = map.clone();
        protect_low_ram(&mut clipped);
        assert_eq!(clipped[2], expected_clipped);

        assert_eq!(received::release_boot_memory(&mut map, &[]).count, 2);
        assert_eq!(
            &map[..],
            &[
                region(0..0x1000, Reserved),
                region(0x1ff000..0x200000, Reserved),
                region(0x200000..0x201000, Free),
                region(0x300000..0x302000, Free),
            ]
        );
    }
}
