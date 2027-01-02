//! Restricted single-vCPU Q35 profile. Only the donated bank is free before takeover.

use super::{
    HandoffError, X86WarmHandoff,
    memory::BootMap,
    protocol::{HandoffRecord, MemoryRegion, memory_kind},
};
use crate::{
    boot_resources::{AllocationSnapshot, PAGE_SIZE, PhysicalRange},
    mem::{MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType},
};

const INVALID: HandoffError = HandoffError::InvalidTarget;

fn add(record: &mut HandoffRecord, start: u64, end: u64, kind: u32) -> Result<(), HandoffError> {
    if start == end {
        return Ok(());
    }
    let len = end.checked_sub(start).ok_or(INVALID)?;
    let index = record.memory_map_len as usize;
    let (used, spare) = record
        .memory_map
        .split_at_mut_checked(index)
        .ok_or(INVALID)?;
    if let Some(last) = used.last_mut()
        && last.kind == kind
        && last.range.end() == Some(start)
    {
        last.range.len += len;
        return Ok(());
    }
    *spare.first_mut().ok_or(INVALID)? = MemoryRegion::new(start, len, kind);
    record.memory_map_len += 1;
    Ok(())
}

// Only the leased bank may be freed before takeover.
fn append_previous(
    record: &mut HandoffRecord,
    bank: PhysicalRange,
    descriptors: &[MemoryDescriptor],
) -> Result<(), HandoffError> {
    use MemoryCache::{Device, Normal};
    use MemoryMapping::Mapped;
    use MemoryType::{
        BootData, FirmwareRuntime, Free, KImage, Mmio, PerCpuData, Ram, ReclaimableInitramfs,
        Reserved,
    };
    use memory_kind::{MMIO, RECLAIMABLE, RESERVED};
    let end = bank.end().ok_or(INVALID)?;
    let mut cursor = bank.start;
    for desc in descriptors {
        let start = desc.physical_start as u64;
        let stop = start
            .checked_add(desc.size_in_bytes as u64)
            .ok_or(INVALID)?;
        let kind = match (desc.memory_type, desc.mapping) {
            (Mmio | FirmwareRuntime, Mapped { cache: Device, .. }) => MMIO,
            (FirmwareRuntime, Mapped { cache: Normal, .. }) => RESERVED,
            (Reserved, mapping) if mapping == Reserved.default_mapping() => RESERVED,
            (
                Free | KImage | PerCpuData | BootData | ReclaimableInitramfs,
                Mapped {
                    cache: Normal,
                    writable: true,
                    ..
                },
            ) => RECLAIMABLE,
            (Ram, _) => continue,
            _ => return Err(INVALID),
        };
        if stop <= bank.start || start >= end {
            add(record, start, stop, kind)?;
            continue;
        }
        if !matches!(desc.memory_type, Free | ReclaimableInitramfs) {
            return Err(INVALID);
        }
        let lo = start.max(bank.start);
        let hi = stop.min(end);
        // Replacing the bank must not mask a gap or overlap.
        if lo != cursor || hi <= lo {
            return Err(INVALID);
        }
        cursor = hi;
        add(record, start, lo, kind)?;
        add(record, hi, stop, kind)?;
    }
    if cursor != end {
        return Err(INVALID);
    }
    Ok(())
}

fn has_early_boot_free_space(map: &BootMap) -> bool {
    let descriptors = map.regions[..map.len]
        .iter()
        .filter(|region| region.kind == memory_kind::FREE)
        .filter_map(|region| {
            let start = usize::try_from(region.range.start).ok()?;
            let end = usize::try_from(region.range.end()?).ok()?;
            (start < end).then(|| MemoryDescriptor::new_with_range(start..end, MemoryType::Free))
        });
    crate::mem::ram::select_boot_allocations(
        descriptors,
        &crate::mem::NoMapRegions::default(),
        None,
        crate::smp::BootCpuLayout::minimum_single_cpu(),
        Ok,
    )
    .is_ok()
}

fn q35_retained(map: &BootMap, bank: PhysicalRange, addr: usize, bytes: usize) -> bool {
    let range = PhysicalRange::new(addr as u64, bytes as u64);
    addr != 0
        && range.valid()
        && range.end().is_some_and(|limit| limit <= 1 << 31)
        && !range.overlaps(bank)
        && map.contains_kind(range.start, range.len, memory_kind::RESERVED)
}

impl X86WarmHandoff {
    fn prepare_q35_map(
        record: &mut HandoffRecord,
        bank: PhysicalRange,
        image: PhysicalRange,
        archive: PhysicalRange,
        cmdline: &str,
        entry: u64,
        (caller, rsdp, descriptors): (PhysicalRange, u64, &[MemoryDescriptor]),
    ) -> Result<(Self, BootMap), HandoffError> {
        use memory_kind::{BOOT_DATA, FREE, RECLAIMABLE};
        let end = bank.end().ok_or(INVALID)?;
        if end > 1 << 31
            || !bank.contains(image)
            || image.start != bank.start + (2 << 20)
            || !bank.start.is_multiple_of(2 << 20)
        {
            return Err(INVALID);
        }
        *record = HandoffRecord::empty();
        record.caller_image = caller;
        if record.caller_image.overlaps(bank) {
            return Err(INVALID);
        }
        record.image = image;
        record.set_cmdline(cmdline)?;
        let allocate = |record: &mut HandoffRecord, range| {
            let index = record.allocation_count as usize;
            record.allocations[index] = AllocationSnapshot {
                resource_id: index as u64 + 1,
                range,
            };
            record.allocation_count += 1;
        };
        allocate(record, image);
        add(record, bank.start, image.start, RECLAIMABLE)?;
        let mut stop = image.end().ok_or(INVALID)?;
        add(record, image.start, stop, BOOT_DATA)?;
        if archive.len != 0 {
            let len = archive
                .len
                .checked_next_multiple_of(PAGE_SIZE)
                .ok_or(INVALID)?;
            let aligned = PhysicalRange::new(archive.start, len);
            if !bank.contains(aligned) || archive.start < stop {
                return Err(INVALID);
            }
            record.archive = archive;
            allocate(record, aligned);
            add(record, stop, archive.start, FREE)?;
            stop = aligned.end().ok_or(INVALID)?;
            add(record, archive.start, stop, BOOT_DATA)?;
        }
        add(record, stop, end, FREE)?;
        append_previous(record, bank, descriptors)?;
        let (plan, map) = Self::prepare_with_map(
            record,
            bank.start + 65536,
            rsdp,
            PhysicalRange::new(bank.start + (1 << 20), 1 << 20),
            entry,
        )?;
        if !has_early_boot_free_space(&map) {
            return Err(INVALID);
        }
        Ok((plan, map))
    }

    /// Builds a post-EBS Q35 plan with 2 MiB reserved for transition storage.
    ///
    /// Passing an empty `cmdline` explicitly clears the receiver's built-in command
    /// line without falling back to `KERNEL_BUILTIN_CMDLINE`.
    ///
    /// Only unallocated pages inside `bank` are `FREE` before takeover. This
    /// check rejects layouts without one contiguous `FREE` gap for the minimum
    /// single-CPU per-CPU storage, primary stack, and root page-table frame;
    /// callers must size `bank` so one contiguous gap fits the target kernel's
    /// actual per-CPU template, boot stack, and early page-table frames.
    ///
    /// # Safety
    /// Keep firmware tables readable and immutable, and own the mapped bank with
    /// the record at offset 64 KiB and both payloads in their declared ranges.
    pub unsafe fn prepare_q35(
        record: &mut HandoffRecord,
        bank: PhysicalRange,
        image: PhysicalRange,
        archive: PhysicalRange,
        cmdline: &str,
        entry: u64,
    ) -> Result<Self, HandoffError> {
        let rsdp = crate::rsdp_addr_phys().ok_or(INVALID)?;
        let caller = crate::mem::kimage_range();
        let caller = PhysicalRange::new(caller.start as u64, caller.len() as u64);
        // SAFETY: immutable firmware tables are checked before each phys_to_virt read.
        unsafe {
            Self::prepare_q35_with(
                record,
                bank,
                (image, archive),
                cmdline,
                entry,
                (
                    caller,
                    rsdp,
                    crate::smp::cpu_count(),
                    crate::mem::memory_map(),
                ),
                crate::mem::phys_to_virt,
            )
        }
    }

    /// # Safety
    /// `to_virt` must map every retained firmware range accepted by `q35_retained`
    /// to readable, immutable bytes for its full length.
    unsafe fn prepare_q35_with(
        record: &mut HandoffRecord,
        bank: PhysicalRange,
        (image, archive): (PhysicalRange, PhysicalRange),
        cmdline: &str,
        entry: u64,
        (caller, rsdp, cpu_count, descriptors): (PhysicalRange, usize, usize, &[MemoryDescriptor]),
        to_virt: impl Fn(usize) -> *mut u8,
    ) -> Result<Self, HandoffError> {
        if cpu_count != 1 {
            return Err(INVALID);
        }
        let (plan, map) = Self::prepare_q35_map(
            record,
            bank,
            image,
            archive,
            cmdline,
            entry,
            (caller, rsdp as u64, descriptors),
        )?;
        let retained = |addr: usize, bytes: usize| q35_retained(&map, bank, addr, bytes);
        // SAFETY: caller guarantees `to_virt` maps every retained firmware range.
        unsafe { crate::acpi::validate_warm_acpi_with(rsdp, retained, to_virt) }.ok_or(INVALID)?;
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use memory_kind::{MMIO, RECLAIMABLE, RESERVED};

    use super::*;

    #[test]
    fn bank_removes_only_owned_pages_and_defers_both_sides() {
        let bank = PhysicalRange::new(0x4000, 0x4000);
        let region = MemoryDescriptor::new_with_range;
        let mut entries = [
            region(0x1000..0x2000, MemoryType::Reserved),
            region(0x2000..0x3000, MemoryType::BootData),
            region(0x3000..0x6000, MemoryType::Free),
            region(0x6000..0xa000, MemoryType::Free),
            region(0xa000..0xb000, MemoryType::Mmio),
        ];
        let mut record = HandoffRecord::empty();
        append_previous(&mut record, bank, &entries).unwrap();
        assert_eq!(record.memory_map_len, 4);
        for (r, (start, len, kind)) in record.memory_map[..4].iter().zip([
            (0x1000, 0x1000, RESERVED),
            (0x2000, 0x2000, RECLAIMABLE),
            (0x8000, 0x2000, RECLAIMABLE),
            (0xa000, 0x1000, MMIO),
        ]) {
            assert_eq!((r.range.start, r.range.len, r.kind), (start, len, kind));
        }
        for (start, kind) in [
            (0x7000, MemoryType::Free),
            (0x5000, MemoryType::Free),
            (0x6000, MemoryType::Reserved),
            (0x6000, MemoryType::BootData),
        ] {
            entries[3] = region(start..0xa000, kind);
            assert!(append_previous(&mut HandoffRecord::empty(), bank, &entries).is_err());
        }

        entries[3] = region(0x6000..0xa000, MemoryType::Free);
        entries[4] = region(0xa000..0xb000, MemoryType::Reserved);
        entries[4].mapping = MemoryMapping::NoMap;
        assert!(append_previous(&mut HandoffRecord::empty(), bank, &entries).is_err());

        entries[4] = region(0xa000..0xb000, MemoryType::FirmwareRuntime);
        for (cache, expected) in [
            (MemoryCache::Device, Ok(MMIO)),
            (MemoryCache::Normal, Ok(RESERVED)),
            (MemoryCache::Uncached, Err(INVALID)),
        ] {
            entries[4].mapping = MemoryMapping::Mapped {
                cache,
                writable: false,
                executable: false,
            };
            let mut record = HandoffRecord::empty();
            let result = append_previous(&mut record, bank, &entries);
            assert_eq!(result.map(|_| record.memory_map[3].kind), expected);
        }
    }

    #[test]
    fn q35_empty_cmdline_clears_builtin_fallback() {
        extern crate std;

        use page_table_generic::{PhysAddr, VirtAddr};

        const CHILD: &str = "SOMEBOOT_TEST_Q35_EMPTY_CMDLINE";
        let Some(expected) = std::env::var_os(CHILD) else {
            assert!(!crate::cmdline::has_handoff_cmdline());
            assert_eq!(
                crate::cmdline::cmdline(),
                option_env!("KERNEL_BUILTIN_CMDLINE")
            );
            for expected in ["", "console=ttyS0"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .env(CHILD, expected)
                    .args([
                        "--exact",
                        "handoff::bank::tests::q35_empty_cmdline_clears_builtin_fallback",
                        "--nocapture",
                    ])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let stdout = std::string::String::from_utf8_lossy(&output.stdout);
                assert!(stdout.contains("1 passed"), "{output:?}");
            }
            return;
        };
        let expected = expected.to_str().unwrap();

        #[repr(C, align(4096))]
        struct Tables([u8; 36], [u8; 44], [u8; 44]);
        let mut tables = Tables([0; 36], [0; 44], [0; 44]);
        crate::acpi::init_test_tables(&mut tables.0, &mut tables.1, &mut tables.2);
        let rsdp = tables.0.as_ptr() as usize;
        let mut record = HandoffRecord::empty();
        let start = core::ptr::from_ref(&record) as usize;
        let end = (start + size_of::<HandoffRecord>()).next_multiple_of(4096);
        let region = MemoryDescriptor::new_with_range;
        let mut descriptors = [
            region(0x10_0000..0x40_0000, MemoryType::KImage),
            region(0x40_0000..0x200_0000, MemoryType::Free),
            region((start & !4095)..end, MemoryType::Reserved),
            region(rsdp..rsdp + size_of::<Tables>(), MemoryType::Reserved),
        ];
        descriptors.sort_unstable_by_key(|desc| desc.physical_start);

        let bank = PhysicalRange::new(0x80_0000, 0x21_0000);
        let caller = PhysicalRange::new(0x20_0000, 0x10_0000);
        let image = PhysicalRange::new(0xa0_0000, 0xb000);
        let archive = PhysicalRange::default();
        let entry = 0xa0_0100;
        record.set_cmdline("stale=1").unwrap();
        let (_plan, _) = X86WarmHandoff::prepare_q35_map(
            &mut record,
            bank,
            image,
            archive,
            expected,
            entry,
            (caller, rsdp as u64, &descriptors),
        )
        .unwrap();
        assert_eq!(record.cmdline(), Ok(expected));
        assert!(!crate::cmdline::has_handoff_cmdline());
        assert!(!crate::handoff::received::has_pending_takeover());

        let info = crate::entry::PrimaryCpuInitInfo {
            kernel_start: PhysAddr::from_usize(image.start as usize),
            kernel_end: PhysAddr::from_usize(image.end().unwrap() as usize),
            kernel_start_link: VirtAddr::from_usize(image.start as usize),
        };
        // SAFETY: The isolated child publishes once while the initialized record
        // and ACPI tables remain readable and immutable at their reserved addresses.
        let map = unsafe { crate::handoff::received::x86_64::receive(&record, rsdp, &info) };
        assert!(has_early_boot_free_space(&map));
        assert!(crate::cmdline::has_handoff_cmdline());
        assert_eq!(crate::cmdline::cmdline(), Some(expected));
        assert!(crate::handoff::received::has_pending_takeover());
    }

    #[test]
    fn q35_requires_one_contiguous_early_free_gap_inside_bank() {
        use memory_kind::FREE;
        let bank = PhysicalRange::new(0x80_0000, 0x21_0000);
        let caller = PhysicalRange::new(0x20_0000, 0x10_0000);
        let entries = [
            MemoryDescriptor::new_with_range(0..0x10_0000, MemoryType::Reserved),
            MemoryDescriptor::new_with_range(0x10_0000..0x40_0000, MemoryType::KImage),
            MemoryDescriptor::new_with_range(0x40_0000..0x200_0000, MemoryType::Free),
            MemoryDescriptor::new_with_range(0xfec0_0000..0xfec0_1000, MemoryType::Mmio),
        ];
        let plan = |image_len, archive| {
            let mut record = HandoffRecord::empty();
            X86WarmHandoff::prepare_q35_map(
                &mut record,
                bank,
                PhysicalRange::new(0xa0_0000, image_len),
                archive,
                "console=ttyS0",
                0xa0_0100,
                (caller, 0x9000, &entries),
            )
        };
        for (image_len, archive) in [
            (0x1_0000, PhysicalRange::default()),
            (0xe000, PhysicalRange::new(0xa0_e000, 0x1001)),
            (0xa000, PhysicalRange::new(0xa0_c000, 0x1001)),
        ] {
            assert_eq!(plan(image_len, archive).err(), Some(INVALID));
        }

        let split = BootMap::from_regions(&[
            MemoryRegion::new(0x40_0000, 0x2000, FREE),
            MemoryRegion::new(0x40_3000, 0x2000, FREE),
        ])
        .unwrap();
        assert!(!has_early_boot_free_space(&split));

        let (_, map) = plan(0xb000, PhysicalRange::new(0xa0_e000, 0x1001)).unwrap();
        assert!(has_early_boot_free_space(&map));
        let mut free = map.regions[..map.len]
            .iter()
            .filter(|r| r.kind == FREE)
            .map(|r| r.range);
        assert_eq!(free.next(), Some(PhysicalRange::new(0xa0_b000, 0x3000)));
        assert_eq!(free.next(), None);
        assert!(map.contains_kind(0x40_0000, 0x40_0000, RECLAIMABLE));
        assert!(map.contains_kind(0x80_0000, 0x20_0000, RECLAIMABLE));
        assert!(map.contains_kind(0xa1_0000, 0x15f_0000, RECLAIMABLE));

        // Tail free space works with no archive or after an undersized gap.
        for (image_len, archive, expected) in [
            (
                0xd000,
                PhysicalRange::default(),
                &[PhysicalRange::new(0xa0_d000, 0x3000)][..],
            ),
            (
                0xa000,
                PhysicalRange::new(0xa0_c000, 0x1000),
                &[
                    PhysicalRange::new(0xa0_a000, 0x2000),
                    PhysicalRange::new(0xa0_d000, 0x3000),
                ][..],
            ),
        ] {
            let (_, map) = plan(image_len, archive).unwrap();
            let mut free = map.regions[..map.len]
                .iter()
                .filter(|r| r.kind == FREE)
                .map(|r| r.range);
            for want in expected {
                assert_eq!(free.next(), Some(*want));
            }
            assert_eq!(free.next(), None);
            assert!(map.contains_kind(0x40_0000, 0x40_0000, RECLAIMABLE));
            assert!(map.contains_kind(0x80_0000, 0x20_0000, RECLAIMABLE));
            assert!(map.contains_kind(0xa1_0000, 0x15f_0000, RECLAIMABLE));
        }
    }

    #[test]
    fn q35_retained_rejects_fadt_indirect_tables_in_bank_or_reclaimable() {
        let mut dsdt = [0u8; 64];
        dsdt[..4].copy_from_slice(b"DSDT");
        dsdt[4..8].copy_from_slice(&64u32.to_le_bytes());
        let mut facs = [0u8; 64];
        facs[..4].copy_from_slice(b"FACS");
        facs[4..8].copy_from_slice(&64u32.to_le_bytes());

        const RSDP_PA: usize = 0x10_0000;
        const XSDT_PA: usize = 0x10_1000;
        const FADT_PA: usize = 0x10_2000;
        const DSDT_OK: usize = 0x10_3000;
        const DSDT_SPILL: usize = 0x10_3fd0;
        const DSDT_HIGH: usize = 0x8000_0000;
        const BANK_START: u64 = 0x80_0000;
        const DSDT_BANK: usize = BANK_START as usize + 0x20_0000;
        const FACS_OK: usize = 0x10_3100;
        const FACS_BANK: usize = BANK_START as usize + 0x20_1000;

        let region = MemoryDescriptor::new_with_range;
        let descriptors = [
            region(0x10_0000..0x10_4000, MemoryType::Reserved),
            region(0x10_4000..0x20_0000, MemoryType::Free),
            region(0x40_0000..0x200_0000, MemoryType::Free),
            region(DSDT_HIGH..DSDT_HIGH + 0x1000, MemoryType::Reserved),
        ];
        let bank = PhysicalRange::new(BANK_START, 0x20_8000);
        let image = PhysicalRange::new(BANK_START + 0x20_0000, 0x1000);
        let caller = PhysicalRange::new(0x40_0000, 0x40_0000);

        let check_with_cpus = |cpu_count: usize, dsdt_pa: usize, facs_pa: usize| {
            let mut fadt = [0u8; core::mem::size_of::<::acpi::sdt::fadt::Fadt>()];
            crate::acpi::init_test_fadt(&mut fadt, 2, 0, dsdt_pa as u64, 0, facs_pa as u64);
            let (mut rsdp, mut xsdt) = ([0u8; 36], [0u8; 44]);
            crate::acpi::init_test_rsdp_xsdt(&mut rsdp, &mut xsdt, XSDT_PA as u64, FADT_PA as u64);
            let touched_denied = core::cell::Cell::new(false);
            let mut record = HandoffRecord::empty();
            // SAFETY: synthetic physical addresses resolve to live stack fixtures;
            // bank and >= 2 GiB addresses are rejected before `to_virt` is called.
            let ok = unsafe {
                X86WarmHandoff::prepare_q35_with(
                    &mut record,
                    bank,
                    (image, PhysicalRange::default()),
                    "kexec",
                    image.start + 0x100,
                    (caller, RSDP_PA, cpu_count, &descriptors),
                    |addr| match addr {
                        RSDP_PA => rsdp.as_ptr().cast_mut(),
                        XSDT_PA => xsdt.as_ptr().cast_mut(),
                        FADT_PA => fadt.as_ptr().cast_mut(),
                        a if a == dsdt_pa => {
                            if matches!(a, DSDT_BANK | DSDT_HIGH) {
                                touched_denied.set(true);
                            }
                            dsdt.as_ptr().cast_mut()
                        }
                        a if a == facs_pa => {
                            if a == FACS_BANK {
                                touched_denied.set(true);
                            }
                            facs.as_ptr().cast_mut()
                        }
                        _ => core::ptr::null_mut(),
                    },
                )
            };
            (ok.is_ok(), touched_denied.get())
        };

        let check = |dsdt_pa: usize, facs_pa: usize| check_with_cpus(1, dsdt_pa, facs_pa);
        assert_eq!(check(DSDT_OK, FACS_OK), (true, false));
        assert_eq!(check(DSDT_OK, 0), (true, false));
        assert_eq!(check_with_cpus(0, DSDT_OK, FACS_OK), (false, false));
        assert_eq!(check_with_cpus(2, DSDT_OK, FACS_OK), (false, false));
        assert_eq!(check(DSDT_SPILL, FACS_OK), (false, false));
        assert_eq!(check(DSDT_BANK, FACS_OK), (false, false));
        assert_eq!(check(DSDT_HIGH, FACS_OK), (false, false));
        assert_eq!(check(DSDT_OK, FACS_BANK), (false, false));
    }
}
