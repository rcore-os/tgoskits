//! Post-EBS x86_64 handoff under the loader's identity mapping.
use crate::{
    acpi, boot_payload, cmdline, entry,
    handoff::{
        memory::BootMap,
        protocol::{HandoffRecord, memory_kind},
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
    if record.image.start != image.start as u64 || record.image.end() != Some(image.end as u64) {
        return Err("target image range mismatch");
    }
    let map = map.ok_or("invalid receiver memory map")?;
    let reserved = |addr: usize, len: usize| {
        addr != 0
            && len != 0
            && addr.checked_add(len).is_some()
            && map.contains_kind(addr as u64, len as u64, memory_kind::RESERVED)
    };
    if !reserved(pointer as usize, size_of::<HandoffRecord>()) {
        return Err("record is not reserved");
    }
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
    if !validated.cmdline.is_empty() {
        cmdline::set_cmdline(validated.cmdline);
    }
    if record.archive.len != 0 {
        let end = record.archive.end().expect("validated archive range");
        boot_payload::stage_uefi(record.archive.start as usize, end as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        boot_resources::{AllocationSnapshot, PhysicalRange, ResourceSnapshot},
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
        struct Tables([u8; 36], [u8; 44]);
        let mut tables = Tables([0; 36], [0; 44]);
        acpi::init_test_tables(&mut tables.0, &mut tables.1);
        let rsdp = tables.0.as_ptr() as usize;
        let reject = |pointer: *const HandoffRecord, image, reason| {
            // SAFETY: each case supplies null or a live record and retained stack tables.
            assert_eq!(
                unsafe { validate(pointer, rsdp, image) }.err(),
                Some(reason)
            );
            assert_unpublished();
        };
        reject(core::ptr::null(), IMAGE, "invalid record");
        let mut record = HandoffRecord::empty();
        reject(&record, IMAGE, "invalid record");
        let image = PhysicalRange::new(IMAGE.start as u64, IMAGE.len() as u64);
        let spec = HandoffSpec {
            image,
            cmdline: None,
            initramfs: None,
            metadata: None,
            preserve: &[],
        };
        reject(
            &HandoffRecord::for_firmware(spec).unwrap(),
            IMAGE,
            "boot services have not exited",
        );

        let region = |range, kind| MemoryRegion {
            range,
            kind,
            reserved: 0,
        };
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
        record.memory_map[0] = region(image, memory_kind::BOOT_DATA);
        record.memory_map_len = 1;
        record.resources[0] = ResourceSnapshot {
            id: 1,
            range: image,
            initialized: 0,
        };
        record.resource_count = 1;
        reject(&record, IMAGE, "boot resources are unsupported");
        record.resource_count = 0;
        reject(
            &record,
            IMAGE.start..IMAGE.end + 4096,
            "target image range mismatch",
        );
        reject(&record, IMAGE, "record is not reserved");

        let archive = PhysicalRange::new(0x400000, 4096);
        record.archive = archive;
        record.allocations[1] = AllocationSnapshot {
            resource_id: 1,
            range: archive,
        };
        record.allocation_count = 2;
        record.memory_map[1] = region(archive, memory_kind::BOOT_DATA);

        let start = core::ptr::from_ref(&record) as usize;
        let base = start & !4095;
        let end = (start + size_of::<HandoffRecord>()).next_multiple_of(4096);
        record.memory_map[2] = region(
            PhysicalRange::new(base as u64, (end - base) as u64),
            memory_kind::RESERVED,
        );
        record.memory_map_len = 3;
        reject(&record, IMAGE, "invalid ACPI 2.0 RSDP or XSDT");
        record.memory_map[3] = region(PhysicalRange::new(rsdp as u64, 4096), memory_kind::RESERVED);
        record.memory_map_len = 4;
        // SAFETY: both fixtures remain in place until validation finishes.
        let valid = unsafe { validate(&record, rsdp, IMAGE) }.unwrap();
        assert!(core::ptr::eq(valid.record, &record));
        assert_eq!(valid.record.archive, archive);
        assert_eq!(valid.cmdline, "console=ttyS0");
        assert!(
            valid
                .map
                .contains_kind(image.start, image.len, memory_kind::BOOT_DATA)
        );
        assert_unpublished();
    }
}
