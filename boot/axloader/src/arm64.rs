//! Direct AArch64 handoff at the active exception level for validated uncompressed Linux `Image` payloads.
//!
//! All validation, page allocation, FDT cloning, trampoline copying, and
//! dedicated identity-table construction happen in [`BootExecution::prepare`]
//! before the runtime commits to shutdown. Any error drops owned pages without
//! modifying the live device tree, active page tables, or runtime state.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use core::{num::NonZeroUsize, ptr};

use ax_alloc::{OwnedPages, PageRequest, UsageKind, global_allocator};
#[cfg(not(feature = "direct-el2"))]
use ax_cpu::boot::El1 as ActiveEl;
#[cfg(feature = "direct-el2")]
use ax_cpu::boot::El2 as ActiveEl;
use ax_cpu::{
    cache::{CacheRange, DataCacheOperation, flush_icache_all, maintain_dcache_to_poc},
    registers::current_exception_level,
};
use ax_plat::{
    arch::paging::{MappingFlags, StageOneGeometry, stage_one_descriptors},
    boot::ExecutionSnapshot,
    mem::{MemRegionFlags, PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr, phys_memory_regions},
};
use ax_runtime::{emergency_console, handoff};
use axloader::{
    arm64_image::{
        self, Arm64ImageError, IMAGE_ALIGNMENT, NORMAL_WB_RW_ALLOC_MAIR_ATTR, ValidatedArm64Image,
    },
    boot_job::operation_error,
};
use httpboot_protocol::DeviceOperationError;

mod dtb;

use self::dtb::{
    SourceFdt, ValidatedTargetFdt, build_target_dtb, collect_forbidden_ranges, read_live_fdt,
    read_target_fdt,
};

/// MAIR attribute slot assigned to Normal Write-Back memory by the shared
/// AArch64 stage-one descriptor encoder.
const STAGE_ONE_NORMAL_MAIR_SLOT: u8 = 1;

#[cfg(not(feature = "direct-el2"))]
const EXPECTED_EXCEPTION_LEVEL: usize = 1;
#[cfg(feature = "direct-el2")]
const EXPECTED_EXCEPTION_LEVEL: usize = 2;

/// Owned physical buffers prepared for an irreversible AArch64 handoff.
pub(crate) struct BootExecution {
    kernel: OwnedRegion,
    initrd: Option<InitrdRegion>,
    dtb: OwnedRegion,
    trampoline: OwnedRegion,
    identity_tables: IdentityPageTable,
    text_offset: u64,
    image_size: u64,
}

struct OwnedRegion {
    _pages: OwnedPages,
    phys: u64,
    virt: VirtAddr,
    alloc_bytes: usize,
}

struct InitrdRegion {
    region: OwnedRegion,
    payload_bytes: usize,
}

struct IdentityPageTable {
    tables: Vec<OwnedRegion>,
    #[cfg(feature = "direct-el2")]
    switch_mappings: Vec<PageMapping>,
}

#[derive(Clone, Copy)]
struct PageMapping {
    va: u64,
    pa: u64,
}

struct TranslationGeometry {
    va_bits: u32,
    window_end: u64,
    stage_one: StageOneGeometry,
}

impl BootExecution {
    /// Validates the uploaded kernel, command line, optional initramfs, and
    /// optional target DTB, allocates all target physical buffers, prepares a
    /// private DTB copy, and prepares an identity-mapped trampoline without
    /// mutating active state.
    pub(crate) fn prepare(
        kernel: &[u8],
        cmdline: Option<&str>,
        initramfs: Option<&[u8]>,
        target_dtb: Option<&[u8]>,
    ) -> Result<Self, DeviceOperationError> {
        if !handoff::supported() {
            return Err(prepare_error(
                "runtime handoff is unsupported in this configuration",
            ));
        }
        if current_exception_level() != EXPECTED_EXCEPTION_LEVEL {
            return Err(prepare_error(alloc::format!(
                "AArch64 direct handoff requires current EL{EXPECTED_EXCEPTION_LEVEL}"
            )));
        }
        axplat_dyn::InterruptController::check_handoff().map_err(prepare_error)?;
        if !ActiveEl::is_mmu_enabled() {
            return Err(prepare_error(alloc::format!(
                "AArch64 EL{EXPECTED_EXCEPTION_LEVEL} MMU must be enabled before preparing \
                 transition trampoline"
            )));
        }
        if let Some(value) = cmdline {
            arm64_image::validate_cmdline(value)
                .map_err(|error| operation_error("invalid_boot_manifest", error.to_string()))?;
        }

        // The counter frequency is a firmware property shared by all CPUs.
        // Never guess it, or change it on just the primary CPU.
        let counter_hz = ax_cpu::timer::counter_frequency();
        if counter_hz == 0 {
            return Err(prepare_error("firmware did not initialize CNTFRQ_EL0"));
        }
        let validated = arm64_image::parse_and_validate(kernel).map_err(image_error)?;
        let geometry = probe_translation_geometry()?;
        let source_fdt = read_live_fdt()?;
        let target_fdt = target_dtb
            .map(|bytes| read_target_fdt(bytes, &source_fdt))
            .transpose()?;
        let output_root_addr_cells = target_fdt
            .as_ref()
            .map_or(source_fdt.root_address_cells(), |item| {
                item.root_address_cells()
            });
        let forbidden_ranges = collect_forbidden_ranges(&source_fdt, target_fdt.as_ref())?;
        let window = placement_window(geometry.window_end)?;

        let kernel_region =
            allocate_and_copy_kernel(&validated, kernel, window, &forbidden_ranges)?;
        let initrd_window_end = if output_root_addr_cells == 1 {
            geometry.window_end.min(1u64 << 32)
        } else {
            geometry.window_end
        };
        let initrd_region = match initramfs.filter(|bytes| !bytes.is_empty()) {
            Some(bytes) => Some(allocate_and_copy_initrd(
                bytes,
                &kernel_region,
                initrd_window_end,
                &forbidden_ranges,
            )?),
            None => None,
        };
        let initrd_span = initrd_region
            .as_ref()
            .map(|item| (item.region.phys, item.payload_bytes as u64));

        let dtb_bytes = build_target_dtb(&source_fdt, target_fdt.as_ref(), cmdline, initrd_span)?;
        let dtb_region = allocate_and_copy_bytes(&dtb_bytes, window, &forbidden_ranges, "DTB")?;
        let trampoline = allocate_and_copy_trampoline(window)?;
        let identity_tables = IdentityPageTable::build(
            trampoline.phys,
            geometry.va_bits,
            geometry.stage_one,
            window,
        )?;

        let execution = Self {
            kernel: kernel_region,
            initrd: initrd_region,
            dtb: dtb_region,
            trampoline,
            identity_tables,
            text_offset: validated.header.text_offset,
            image_size: validated.header.image_size,
        };
        execution.verify_layout(&source_fdt, target_fdt.as_ref(), geometry.window_end)?;
        execution.sync_trampoline_and_tables()?;
        std::println!(
            "arm64_prepared: el={EXPECTED_EXCEPTION_LEVEL} cntfrq={counter_hz} entry={:#x} \
             dtb={:#x} trampoline={:#x}",
            execution.kernel.phys,
            execution.dtb.phys,
            execution.trampoline.phys
        );
        Ok(execution)
    }

    /// Shuts down runtime devices and transfers execution to the prepared
    /// AArch64 `Image` at the current EL with the MMU and caches disabled, `x0 = dtb_pa`, and
    /// `x1..x3 = 0`.
    ///
    /// # Safety
    /// The caller must have stopped all competing application tasks and I/O
    /// producers, closed network sockets, and committed any persistent writes.
    pub(crate) unsafe fn handoff(self) -> ! {
        let enter = move |execution: ExecutionSnapshot| {
            // Keep all OwnedPages live inside this frame until the noreturn jump.
            let prepared = self;
            if let Err(reason) = prepared.verify_against_snapshot(&execution) {
                emergency_console::write_fmt(format_args!("arm64_handoff_aborted: {reason}\n"));
                return;
            }
            if current_exception_level() != EXPECTED_EXCEPTION_LEVEL {
                emergency_console::write_fmt(format_args!(
                    "arm64_handoff_aborted: unexpected exception level\n"
                ));
                return;
            }
            if let Err(reason) = prepared.flush_all_to_poc() {
                emergency_console::write_fmt(format_args!(
                    "arm64_handoff_aborted: cache sync failed: {reason}\n"
                ));
                return;
            }

            let l0_pa = PhysAddr::from_usize(prepared.identity_tables.root().phys as usize);
            let dtb_pa = prepared.dtb.phys as usize;
            let kernel_pa = PhysAddr::from_usize(prepared.kernel.phys as usize);
            let trampoline_pa = PhysAddr::from_usize(prepared.trampoline.phys as usize);

            // SAFETY: the bare-metal loader is the sole running CPU with
            // exclusive ownership of the cache hierarchy. All devices and IRQs
            // are quiesced, every target buffer has been cleaned and
            // invalidated to PoC, and the owned transition table maps the
            // trampoline 1:1 (plus the live switch stub at EL2) with RO+X
            // Normal attributes matching the active MAIR/TCR registers.
            unsafe {
                ActiveEl::enter_kernel_via_trampoline(l0_pa, trampoline_pa, kernel_pa, dtb_pa);
            }
        };

        // SAFETY: the caller stopped producers and closed network handles; the
        // closure performs only terminal cache maintenance and the noreturn jump
        // using exclusively owned buffers without allocating.
        unsafe { handoff::enter(enter) }
    }

    fn verify_layout(
        &self,
        source_fdt: &SourceFdt<'_>,
        target_fdt: Option<&ValidatedTargetFdt<'_>>,
        window_end: u64,
    ) -> Result<(), DeviceOperationError> {
        let initrd_span = self
            .initrd
            .as_ref()
            .map(|item| (item.region.phys, item.region.alloc_bytes as u64));
        arm64_image::check_common_window(
            self.kernel.phys,
            self.kernel.alloc_bytes as u64,
            self.text_offset,
            initrd_span,
            self.dtb.phys,
            self.dtb.alloc_bytes as u64,
            window_end,
        )
        .map_err(prepare_image_error)?;
        arm64_image::effective_load_end(self.kernel.phys, self.image_size)
            .map_err(prepare_image_error)?;

        let mut owned_ranges = Vec::with_capacity(8);
        owned_ranges.push((self.kernel.phys, self.kernel.alloc_bytes as u64));
        if let Some(initrd) = &self.initrd {
            owned_ranges.push((initrd.region.phys, initrd.region.alloc_bytes as u64));
        }
        owned_ranges.push((self.dtb.phys, self.dtb.alloc_bytes as u64));
        owned_ranges.push((self.trampoline.phys, self.trampoline.alloc_bytes as u64));
        for table in self.identity_tables.all_regions() {
            owned_ranges.push((table.phys, table.alloc_bytes as u64));
        }
        arm64_image::check_disjoint_ranges(&owned_ranges).map_err(prepare_image_error)?;

        let forbidden_ranges = collect_forbidden_ranges(source_fdt, target_fdt)?;
        arm64_image::check_no_overlap_with_ranges(&owned_ranges, &forbidden_ranges).map_err(
            |error| match error {
                Arm64ImageError::OverlappingRanges => prepare_error(
                    "prepared buffer overlaps the live source DTB or a reserved region",
                ),
                other => prepare_image_error(other),
            },
        )?;
        check_no_overlap_with_platform_reserved(&owned_ranges)?;
        Ok(())
    }

    fn verify_against_snapshot(&self, execution: &ExecutionSnapshot) -> Result<(), &'static str> {
        self.identity_tables.verify_live_mappings()?;
        let mut owned = [(0u64, 0u64); 16];
        let mut count = 0;
        let mut push = |range: (u64, u64)| -> Result<(), &'static str> {
            if count >= owned.len() {
                return Err("too many prepared ranges for snapshot check");
            }
            owned[count] = range;
            count += 1;
            Ok(())
        };
        push((self.kernel.phys, self.kernel.alloc_bytes as u64))?;
        if let Some(initrd) = &self.initrd {
            push((initrd.region.phys, initrd.region.alloc_bytes as u64))?;
        }
        push((self.dtb.phys, self.dtb.alloc_bytes as u64))?;
        push((self.trampoline.phys, self.trampoline.alloc_bytes as u64))?;
        for table in self.identity_tables.all_regions() {
            push((table.phys, table.alloc_bytes as u64))?;
        }

        for &(start, len) in &owned[..count] {
            for active in execution.ranges() {
                let overlaps = arm64_image::ranges_overlap(start, len, active.start, active.len)
                    .map_err(|_| "execution snapshot range overflow")?;
                if overlaps {
                    return Err("prepared buffer overlaps active execution backing");
                }
            }
        }
        Ok(())
    }

    fn sync_trampoline_and_tables(&self) -> Result<(), DeviceOperationError> {
        maintain_region(
            &self.trampoline,
            DataCacheOperation::CleanInvalidate,
            "trampoline",
        )
        .map_err(prepare_error)?;
        for table in self.identity_tables.all_regions() {
            maintain_region(table, DataCacheOperation::Clean, "identity page table")
                .map_err(prepare_error)?;
        }
        flush_icache_all();
        Ok(())
    }

    fn flush_all_to_poc(&self) -> Result<(), &'static str> {
        maintain_region(&self.kernel, DataCacheOperation::CleanInvalidate, "kernel")?;
        if let Some(initrd) = &self.initrd {
            maintain_region(
                &initrd.region,
                DataCacheOperation::CleanInvalidate,
                "initrd",
            )?;
        }
        maintain_region(&self.dtb, DataCacheOperation::CleanInvalidate, "dtb")?;
        maintain_region(
            &self.trampoline,
            DataCacheOperation::CleanInvalidate,
            "trampoline",
        )?;
        for table in self.identity_tables.all_regions() {
            maintain_region(table, DataCacheOperation::Clean, "identity page table")?;
        }
        Ok(())
    }
}

impl IdentityPageTable {
    fn build(
        trampoline_pa: u64,
        va_bits: u32,
        stage_one: StageOneGeometry,
        window: PhysAddrRange,
    ) -> Result<Self, DeviceOperationError> {
        let window_end = window.end.as_usize() as u64;
        let mut tables = Vec::with_capacity(7);
        tables.push(allocate_zeroed_pages(
            1,
            None,
            window,
            UsageKind::PageTable,
            "transition L0 table",
        )?);
        map_4k_page(
            &mut tables,
            PageMapping {
                va: trampoline_pa,
                pa: trampoline_pa,
            },
            va_bits,
            stage_one,
            window,
        )?;

        #[cfg(feature = "direct-el2")]
        let switch_mappings = {
            let mappings = resolve_el2_switch_mappings(window_end)?;
            for &mapping in &mappings {
                map_4k_page(&mut tables, mapping, va_bits, stage_one, window)?;
            }
            mappings
        };
        #[cfg(not(feature = "direct-el2"))]
        let _ = window_end;

        Ok(Self {
            tables,
            #[cfg(feature = "direct-el2")]
            switch_mappings,
        })
    }

    fn root(&self) -> &OwnedRegion {
        &self.tables[0]
    }

    fn all_regions(&self) -> &[OwnedRegion] {
        &self.tables
    }

    fn verify_live_mappings(&self) -> Result<(), &'static str> {
        #[cfg(feature = "direct-el2")]
        {
            if !ActiveEl::identity_geometry().is_some_and(|hw| !hw.vhe_enabled) {
                return Err("EL2 VHE mode or invalid translation geometry at handoff");
            }
            for &mapping in &self.switch_mappings {
                let live_pa = ActiveEl::translate_va(mapping.va as usize)
                    .ok_or("failed to translate EL2 switch stub at handoff")?;
                if live_pa.as_usize() as u64 != mapping.pa {
                    return Err("EL2 switch stub physical mapping changed before handoff");
                }
            }
        }
        Ok(())
    }
}

fn map_4k_page(
    tables: &mut Vec<OwnedRegion>,
    mapping: PageMapping,
    va_bits: u32,
    stage_one: StageOneGeometry,
    window: PhysAddrRange,
) -> Result<(), DeviceOperationError> {
    let indices =
        arm64_image::identity_pt_indices_for_levels(mapping.va, va_bits, stage_one.level_bits)
            .map_err(prepare_image_error)?;

    let mut current = 0usize;
    for &index in &indices[..3] {
        let existing = read_pte(&tables[current], index);
        if !stage_one_descriptors::present(existing) {
            let child = allocate_zeroed_pages(
                1,
                None,
                window,
                UsageKind::PageTable,
                "transition page table",
            )?;
            let child_pa = child.phys;
            let table_raw =
                stage_one_descriptors::new_table(PhysAddr::from_usize(child_pa as usize));
            if !stage_one_descriptors::present(table_raw)
                || stage_one_descriptors::paddr(table_raw, true).as_usize() as u64 != child_pa
            {
                return Err(prepare_error(
                    "stage-one descriptor encoder produced an invalid table entry",
                ));
            }
            write_pte(&tables[current], index, table_raw);
            let child_index = tables.len();
            tables.push(child);
            current = child_index;
        } else {
            if stage_one_descriptors::huge(existing, true) {
                return Err(prepare_error(
                    "transition page table unexpectedly encountered a block descriptor",
                ));
            }
            let child_pa = stage_one_descriptors::paddr(existing, true).as_usize() as u64;
            current = tables
                .iter()
                .position(|table| table.phys == child_pa)
                .ok_or_else(|| {
                    prepare_error("transition page table references an unowned child table")
                })?;
        }
    }

    // Request global read-only executable Normal memory: at EL1 `!USER` keeps
    // nG=0 so `TCR_EL1.A1` cannot cause an ASID mismatch, and at both EL1 and
    // EL2 `!WRITE` remains executable even when `SCTLR.WXN` is set.
    let leaf_raw = stage_one_descriptors::new_page(
        PhysAddr::from_usize(mapping.pa as usize),
        MappingFlags::READ | MappingFlags::EXECUTE,
        false,
    );
    verify_trampoline_leaf(leaf_raw, mapping.pa)?;
    let existing = read_pte(&tables[current], indices[3]);
    if stage_one_descriptors::present(existing) {
        if existing != leaf_raw {
            return Err(prepare_error(
                "transition page table mappings conflict at the same virtual page",
            ));
        }
        return Ok(());
    }
    write_pte(&tables[current], indices[3], leaf_raw);
    Ok(())
}

#[cfg(feature = "direct-el2")]
fn resolve_el2_switch_mappings(window_end: u64) -> Result<Vec<PageMapping>, DeviceOperationError> {
    let (start, end) = ActiveEl::switch_stub_range();
    if start >= end {
        return Err(prepare_error("EL2 switch stub range is invalid"));
    }
    let page_size = PAGE_SIZE_4K;
    let first_page = start & !(page_size - 1);
    let last_page = (end - 1) & !(page_size - 1);
    let mut mappings = Vec::new();
    let mut page_va = first_page;
    loop {
        let pa = ActiveEl::translate_va(page_va)
            .ok_or_else(|| prepare_error("failed to translate executing EL2 switch stub page"))?;
        let pa_u64 = pa.as_usize() as u64;
        if !pa_u64.is_multiple_of(PAGE_SIZE_4K as u64)
            || pa_u64
                .checked_add(PAGE_SIZE_4K as u64)
                .is_none_or(|end_pa| end_pa > window_end)
        {
            return Err(prepare_error(
                "EL2 switch stub physical page is unaligned or outside window",
            ));
        }
        mappings.push(PageMapping {
            va: page_va as u64,
            pa: pa_u64,
        });
        if page_va == last_page {
            break;
        }
        page_va = page_va
            .checked_add(page_size)
            .ok_or_else(|| prepare_error("EL2 switch stub virtual address overflowed"))?;
    }
    Ok(mappings)
}

fn read_pte(table: &OwnedRegion, index: usize) -> usize {
    debug_assert!(index < PAGE_SIZE_4K / core::mem::size_of::<usize>());
    let entries = table.virt.as_ptr().cast::<usize>();
    // SAFETY: `table` owns one initialized 4 KiB page and `index` is bounded by
    // the validated stage-one level width.
    unsafe { entries.add(index).read_volatile() }
}

fn verify_trampoline_leaf(raw: usize, expected_pa: u64) -> Result<(), DeviceOperationError> {
    let flags = stage_one_descriptors::config(raw, false);
    if !stage_one_descriptors::present(raw)
        || stage_one_descriptors::huge(raw, false)
        || !flags.contains(MappingFlags::READ | MappingFlags::EXECUTE)
        || flags.contains(MappingFlags::WRITE)
        || flags.contains(MappingFlags::USER)
        || flags.contains(MappingFlags::DEVICE)
        || flags.contains(MappingFlags::UNCACHED)
        || stage_one_descriptors::paddr(raw, false).as_usize() as u64 != expected_pa
    {
        return Err(prepare_error(
            "stage-one descriptor encoder produced an unexpected trampoline leaf",
        ));
    }
    Ok(())
}

fn write_pte(table: &OwnedRegion, index: usize, descriptor: usize) {
    debug_assert!(index < PAGE_SIZE_4K / core::mem::size_of::<usize>());
    let entries = table.virt.as_mut_ptr().cast::<usize>();
    // SAFETY: `table` owns one zeroed 4 KiB page and `index` is bounded by
    // the validated stage-one level width, keeping the write aligned and in bounds.
    unsafe {
        entries.add(index).write_volatile(descriptor);
    }
}

fn maintain_region(
    region: &OwnedRegion,
    op: DataCacheOperation,
    label: &'static str,
) -> Result<(), &'static str> {
    let range = CacheRange::new(region.virt, region.alloc_bytes).map_err(|_| label)?;
    // SAFETY: `region` exclusively owns the mapped contiguous page span
    // `[region.virt, region.virt + region.alloc_bytes)`, which contains no
    // competing CPU or device writers during this maintenance call.
    unsafe { maintain_dcache_to_poc(op, range) };
    Ok(())
}

fn probe_translation_geometry() -> Result<TranslationGeometry, DeviceOperationError> {
    let stage_one = stage_one_descriptors::geometry();
    let hw = ActiveEl::identity_geometry()
        .ok_or_else(|| prepare_error("invalid active stage-one translation geometry"))?;
    #[cfg(feature = "direct-el2")]
    if hw.vhe_enabled {
        return Err(prepare_error("direct handoff requires non-VHE EL2"));
    }
    #[cfg(not(feature = "direct-el2"))]
    if hw.ttbr0_disabled {
        return Err(prepare_error("TCR_EL1.EPD0 disables TTBR0 walks"));
    }
    // All transition mappings are global, including when TCR_EL1.A1 is set.
    if !hw.tg0_is_4k || stage_one.level_bits.len() != 4 || !(40..=48).contains(&hw.va_bits) {
        return Err(prepare_error(
            "handoff requires four-level 4 KiB translation",
        ));
    }
    if arm64_image::mair_attr_at(hw.mair, STAGE_ONE_NORMAL_MAIR_SLOT)
        != Some(NORMAL_WB_RW_ALLOC_MAIR_ATTR)
    {
        return Err(prepare_error(
            "MAIR slot 1 is not Normal Write-Back RW-alloc memory",
        ));
    }
    Ok(TranslationGeometry {
        va_bits: hw.va_bits,
        window_end: 1u64 << hw.va_bits.min(hw.pa_bits),
        stage_one,
    })
}

fn placement_window(window_end: u64) -> Result<PhysAddrRange, DeviceOperationError> {
    let end = usize::try_from(window_end)
        .map_err(|_| prepare_error("physical address window exceeds usize"))?;
    PhysAddrRange::try_new(PhysAddr::from_usize(0), PhysAddr::from_usize(end))
        .ok_or_else(|| prepare_error("invalid physical address window"))
}

fn check_no_overlap_with_platform_reserved(
    owned_ranges: &[(u64, u64)],
) -> Result<(), DeviceOperationError> {
    for region in phys_memory_regions() {
        if region.flags.contains(MemRegionFlags::FREE)
            && !region.flags.contains(MemRegionFlags::RESERVED)
        {
            continue;
        }
        let start = region.paddr.as_usize() as u64;
        let len = region.size as u64;
        for &(owned_start, owned_len) in owned_ranges {
            if arm64_image::ranges_overlap(owned_start, owned_len, start, len)
                .map_err(prepare_image_error)?
            {
                return Err(prepare_error(
                    "prepared buffer overlaps non-free platform memory region",
                ));
            }
        }
    }
    Ok(())
}

fn allocate_and_copy_kernel(
    validated: &ValidatedArm64Image,
    image: &[u8],
    window: PhysAddrRange,
    forbidden_ranges: &[(u64, u64)],
) -> Result<OwnedRegion, DeviceOperationError> {
    let page_count =
        arm64_image::allocation_pages(validated.allocation_bytes).map_err(image_error)?;
    let alignment = usize::try_from(IMAGE_ALIGNMENT)
        .map_err(|_| prepare_error("IMAGE_ALIGNMENT overflows usize"))?;
    let offset = usize::try_from(validated.header.text_offset)
        .map_err(|_| prepare_error("text_offset overflows usize"))?;

    let region = allocate_zeroed_pages_checked(
        page_count,
        Some((alignment, offset)),
        window,
        UsageKind::Global,
        forbidden_ranges,
        "target AArch64 Image",
    )?;
    if region.phys % IMAGE_ALIGNMENT != validated.header.text_offset {
        return Err(operation_error(
            "image_load_failed",
            "allocator returned misaligned base for target AArch64 Image",
        ));
    }
    copy_into_region(&region, image)?;
    Ok(region)
}

fn allocate_and_copy_initrd(
    bytes: &[u8],
    kernel: &OwnedRegion,
    window_end: u64,
    forbidden_ranges: &[(u64, u64)],
) -> Result<InitrdRegion, DeviceOperationError> {
    let (primary, fallback) = arm64_image::kernel_initrd_allocation_windows(
        kernel.phys,
        kernel.alloc_bytes as u64,
        window_end,
    )
    .map_err(prepare_image_error)?;
    let primary_range = phys_window_from_bounds(primary.0, primary.1)?;
    let region = match allocate_and_copy_bytes(bytes, primary_range, forbidden_ranges, "initramfs")
    {
        Ok(region) => region,
        Err(first_error) => match fallback {
            Some((start, end)) => {
                let fallback_range = phys_window_from_bounds(start, end)?;
                allocate_and_copy_bytes(bytes, fallback_range, forbidden_ranges, "initramfs")?
            }
            None => return Err(first_error),
        },
    };
    Ok(InitrdRegion {
        region,
        payload_bytes: bytes.len(),
    })
}

fn phys_window_from_bounds(start: u64, end: u64) -> Result<PhysAddrRange, DeviceOperationError> {
    let start =
        usize::try_from(start).map_err(|_| prepare_error("initrd window start exceeds usize"))?;
    let end = usize::try_from(end).map_err(|_| prepare_error("initrd window end exceeds usize"))?;
    PhysAddrRange::try_new(PhysAddr::from_usize(start), PhysAddr::from_usize(end))
        .ok_or_else(|| prepare_error("invalid initrd physical address window"))
}

fn allocate_and_copy_trampoline(
    window: PhysAddrRange,
) -> Result<OwnedRegion, DeviceOperationError> {
    let code = ActiveEl::kernel_trampoline_bytes();
    if code.is_empty() || code.len() > PAGE_SIZE_4K {
        return Err(prepare_error("AArch64 handoff trampoline size is invalid"));
    }
    allocate_and_copy_bytes(code, window, &[], "trampoline")
}

fn allocate_and_copy_bytes(
    bytes: &[u8],
    window: PhysAddrRange,
    forbidden_ranges: &[(u64, u64)],
    label: &'static str,
) -> Result<OwnedRegion, DeviceOperationError> {
    if bytes.is_empty() {
        return Err(prepare_error(alloc::format!("{label} buffer is empty")));
    }
    let page_count = bytes.len().div_ceil(PAGE_SIZE_4K);
    let region = allocate_zeroed_pages_checked(
        page_count,
        None,
        window,
        UsageKind::Global,
        forbidden_ranges,
        label,
    )?;
    copy_into_region(&region, bytes)?;
    Ok(region)
}

fn allocate_zeroed_pages(
    page_count: usize,
    align_offset: Option<(usize, usize)>,
    window: PhysAddrRange,
    usage: UsageKind,
    label: &'static str,
) -> Result<OwnedRegion, DeviceOperationError> {
    allocate_zeroed_pages_checked(page_count, align_offset, window, usage, &[], label)
}

fn allocate_zeroed_pages_checked(
    page_count: usize,
    align_offset: Option<(usize, usize)>,
    window: PhysAddrRange,
    usage: UsageKind,
    forbidden_ranges: &[(u64, u64)],
    label: &'static str,
) -> Result<OwnedRegion, DeviceOperationError> {
    let count = NonZeroUsize::new(page_count)
        .ok_or_else(|| prepare_error(alloc::format!("{label} requested zero pages")))?;
    let mut request = PageRequest::contiguous(count, usage).within(window);
    if let Some((alignment, offset)) = align_offset {
        request = request.with_physical_alignment_offset(alignment, offset);
    }
    let mut pages = global_allocator()
        .allocate_pages(request)
        .map_err(|error| {
            operation_error(
                "image_load_failed",
                alloc::format!(
                    "failed to allocate {page_count} contiguous pages for {label}: {error}"
                ),
            )
        })?;
    let segment = pages.contiguous_segment().ok_or_else(|| {
        operation_error(
            "image_load_failed",
            alloc::format!("{label} allocation is not physically contiguous"),
        )
    })?;
    if segment.page_count.get() < page_count {
        return Err(operation_error(
            "image_load_failed",
            alloc::format!("{label} allocation returned fewer pages than requested"),
        ));
    }
    let alloc_bytes = page_count
        .checked_mul(PAGE_SIZE_4K)
        .ok_or_else(|| prepare_error(alloc::format!("{label} byte length overflows")))?;
    let phys = segment.physical_start.as_usize() as u64;
    if !forbidden_ranges.is_empty() {
        let range = [(phys, alloc_bytes as u64)];
        arm64_image::check_no_overlap_with_ranges(&range, forbidden_ranges).map_err(|error| {
            match error {
                Arm64ImageError::OverlappingRanges => prepare_error(alloc::format!(
                    "{label} allocation overlaps the live source DTB or a reserved region"
                )),
                other => prepare_image_error(other),
            }
        })?;
        check_no_overlap_with_platform_reserved(&range)?;
    }
    pages.zero();
    Ok(OwnedRegion {
        _pages: pages,
        phys,
        virt: segment.virtual_start,
        alloc_bytes,
    })
}

fn copy_into_region(region: &OwnedRegion, bytes: &[u8]) -> Result<(), DeviceOperationError> {
    if bytes.len() > region.alloc_bytes {
        return Err(prepare_error("source buffer exceeds owned page allocation"));
    }
    // SAFETY: `region` exclusively owns `region.alloc_bytes` writable bytes at
    // `region.virt`, and `bytes.len() <= region.alloc_bytes`.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), region.virt.as_mut_ptr(), bytes.len());
    }
    Ok(())
}

fn image_error(error: Arm64ImageError) -> DeviceOperationError {
    operation_error("image_load_failed", error.to_string())
}

fn prepare_image_error(error: Arm64ImageError) -> DeviceOperationError {
    operation_error("handoff_prepare_failed", error.to_string())
}

fn prepare_error(message: impl Into<String>) -> DeviceOperationError {
    operation_error("handoff_prepare_failed", message)
}
