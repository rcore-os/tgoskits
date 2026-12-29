//! Direct AArch64 EL1 handoff for validated uncompressed Linux `Image` payloads.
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
use ax_cpu::{
    boot::El1,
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
        self, Arm64ImageError, IMAGE_ALIGNMENT, MAX_DTB_SIZE, MAX_SOURCE_DTB_SIZE,
        NORMAL_WB_RW_ALLOC_MAIR_ATTR, ValidatedArm64Image,
    },
    boot_job::operation_error,
};
use fdt_edit::{Fdt as EditableFdt, Node, Property};
use fdt_raw::Fdt as RawFdt;
use httpboot_protocol::DeviceOperationError;
use someboot::mem::NoMapRegions;

/// MAIR attribute slot assigned to Normal Write-Back memory by the shared
/// AArch64 stage-one descriptor encoder.
const STAGE_ONE_NORMAL_MAIR_SLOT: u8 = 1;

/// Owned physical buffers prepared for an irreversible AArch64 EL1 handoff.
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
    levels: [OwnedRegion; 4],
}

struct TranslationGeometry {
    va_bits: u32,
    window_end: u64,
    stage_one: StageOneGeometry,
}

struct SourceFdt<'a> {
    bytes: &'a [u8],
    phys: u64,
    reservations: Vec<(u64, u64)>,
}

impl BootExecution {
    /// Validates the uploaded kernel, command line, and optional initramfs,
    /// allocates all target physical buffers, rewrites a private DTB copy, and
    /// prepares an identity-mapped trampoline without mutating active state.
    pub(crate) fn prepare(
        kernel: &[u8],
        cmdline: Option<&str>,
        initramfs: Option<&[u8]>,
    ) -> Result<Self, DeviceOperationError> {
        if !handoff::supported() {
            return Err(prepare_error(
                "runtime handoff is unsupported in this configuration",
            ));
        }
        if current_exception_level() != 1 {
            return Err(prepare_error("AArch64 direct handoff requires current EL1"));
        }
        if !El1::is_mmu_enabled() {
            return Err(prepare_error(
                "AArch64 EL1 MMU must be enabled before preparing identity trampoline",
            ));
        }
        if let Some(value) = cmdline {
            arm64_image::validate_cmdline(value)
                .map_err(|error| operation_error("invalid_boot_manifest", error.to_string()))?;
        }

        let validated = arm64_image::parse_and_validate(kernel).map_err(image_error)?;
        let geometry = probe_translation_geometry()?;
        let source_fdt = read_live_fdt()?;
        let window = placement_window(geometry.window_end)?;

        let kernel_region = allocate_and_copy_kernel(&validated, kernel, window)?;
        let initrd_region = match initramfs.filter(|bytes| !bytes.is_empty()) {
            Some(bytes) => Some(allocate_and_copy_initrd(bytes, window)?),
            None => None,
        };
        let initrd_span = initrd_region
            .as_ref()
            .map(|item| (item.region.phys, item.payload_bytes as u64));

        let dtb_bytes = build_target_dtb(source_fdt.bytes, cmdline, initrd_span)?;
        let dtb_region = allocate_and_copy_bytes(&dtb_bytes, window, "DTB")?;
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
        execution.verify_layout(&source_fdt, geometry.window_end)?;
        execution.sync_trampoline_and_tables()?;
        std::println!(
            "arm64_prepared: entry={:#x} dtb={:#x} trampoline={:#x}",
            execution.kernel.phys,
            execution.dtb.phys,
            execution.trampoline.phys
        );
        Ok(execution)
    }

    /// Shuts down runtime devices and transfers execution to the prepared
    /// AArch64 `Image` at EL1 with MMU and caches disabled, `x0 = dtb_pa`, and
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
            if current_exception_level() != 1 {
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

            // SAFETY: the bare-metal loader is the sole running CPU. Its
            // firmware permits EL1 set/way operations, and no other CPU or
            // DMA producer can access the hierarchy during the transition.
            // All devices and IRQs are quiesced on the single CPU, every
            // target buffer has been cleaned and invalidated to PoC, and the
            // owned identity table maps `trampoline_pa` 1:1 with global RO+X
            // Normal attributes matching active `MAIR_EL1`/`TCR_EL1`.
            unsafe {
                El1::enter_kernel_via_trampoline(l0_pa, trampoline_pa, kernel_pa, dtb_pa);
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
        window_end: u64,
    ) -> Result<(), DeviceOperationError> {
        let initrd_span = self
            .initrd
            .as_ref()
            .map(|item| (item.region.phys, item.payload_bytes as u64));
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

        let source_fdt_range = (source_fdt.phys, source_fdt.bytes.len() as u64);
        for &(start, len) in &owned_ranges {
            if arm64_image::ranges_overlap(start, len, source_fdt_range.0, source_fdt_range.1)
                .map_err(prepare_image_error)?
            {
                return Err(prepare_error(
                    "prepared buffer overlaps the live source DTB",
                ));
            }
            for &(rsv_start, rsv_len) in &source_fdt.reservations {
                if arm64_image::ranges_overlap(start, len, rsv_start, rsv_len)
                    .map_err(prepare_image_error)?
                {
                    return Err(prepare_error(
                        "prepared buffer overlaps a device-tree reserved region",
                    ));
                }
            }
        }
        check_no_overlap_with_platform_reserved(&owned_ranges)?;
        Ok(())
    }

    fn verify_against_snapshot(&self, execution: &ExecutionSnapshot) -> Result<(), &'static str> {
        let mut owned = [(0u64, 0u64); 8];
        let mut count = 0;
        owned[count] = (self.kernel.phys, self.kernel.alloc_bytes as u64);
        count += 1;
        if let Some(initrd) = &self.initrd {
            owned[count] = (initrd.region.phys, initrd.region.alloc_bytes as u64);
            count += 1;
        }
        owned[count] = (self.dtb.phys, self.dtb.alloc_bytes as u64);
        count += 1;
        owned[count] = (self.trampoline.phys, self.trampoline.alloc_bytes as u64);
        count += 1;
        for table in self.identity_tables.all_regions() {
            owned[count] = (table.phys, table.alloc_bytes as u64);
            count += 1;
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
        let indices = arm64_image::identity_pt_indices_for_levels(
            trampoline_pa,
            va_bits,
            stage_one.level_bits,
        )
        .map_err(prepare_image_error)?;
        let levels = [
            allocate_zeroed_pages(1, None, window, UsageKind::PageTable, "identity L0 table")?,
            allocate_zeroed_pages(1, None, window, UsageKind::PageTable, "identity L1 table")?,
            allocate_zeroed_pages(1, None, window, UsageKind::PageTable, "identity L2 table")?,
            allocate_zeroed_pages(1, None, window, UsageKind::PageTable, "identity L3 table")?,
        ];

        for level in 0..3 {
            let child_pa = levels[level + 1].phys;
            let table_raw =
                stage_one_descriptors::new_table(PhysAddr::from_usize(child_pa as usize));
            if !stage_one_descriptors::present(table_raw)
                || stage_one_descriptors::paddr(table_raw, true).as_usize() as u64 != child_pa
            {
                return Err(prepare_error(
                    "stage-one descriptor encoder produced an invalid table entry",
                ));
            }
            write_pte(&levels[level], indices[level], table_raw);
        }

        // Request global read-only executable Normal memory: `!USER` keeps nG=0
        // so `TCR_EL1.A1` cannot cause an ASID mismatch, and `!WRITE` remains
        // executable even when `SCTLR_EL1.WXN` is set.
        let leaf_raw = stage_one_descriptors::new_page(
            PhysAddr::from_usize(trampoline_pa as usize),
            MappingFlags::READ | MappingFlags::EXECUTE,
            false,
        );
        verify_trampoline_leaf(leaf_raw, trampoline_pa)?;
        write_pte(&levels[3], indices[3], leaf_raw);

        Ok(Self { levels })
    }

    fn root(&self) -> &OwnedRegion {
        &self.levels[0]
    }

    fn all_regions(&self) -> &[OwnedRegion] {
        &self.levels
    }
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
    if stage_one.level_bits.len() != 4 {
        return Err(prepare_error(
            "platform stage-one geometry is not a four-level table",
        ));
    }
    let hw = El1::identity_geometry().ok_or_else(|| {
        prepare_error("unsupported ID_AA64MMFR0_EL1.PARange or TCR_EL1.IPS value")
    })?;
    if hw.ttbr0_disabled {
        return Err(prepare_error("TCR_EL1.EPD0 disables TTBR0 walks"));
    }
    if !hw.tg0_is_4k {
        return Err(prepare_error("TCR_EL1.TG0 is not 4 KiB"));
    }
    if !(40..=48).contains(&hw.va_bits) {
        return Err(prepare_error(
            "unsupported TCR_EL1.T0SZ for 4-level identity table",
        ));
    }
    if arm64_image::mair_attr_at(hw.mair, STAGE_ONE_NORMAL_MAIR_SLOT)
        != Some(NORMAL_WB_RW_ALLOC_MAIR_ATTR)
    {
        return Err(prepare_error(
            "MAIR_EL1 slot 1 is not Normal Write-Back RW-alloc memory",
        ));
    }
    // `a1_uses_ttbr1_asid` is tolerated only because `IdentityPageTable::build`
    // emits and verifies a global (`!USER`) leaf and `enter_kernel_via_trampoline`
    // issues a full local `tlbi vmalle1`.
    let effective_bits = hw.va_bits.min(hw.pa_bits);
    let window_end = 1u64 << effective_bits;
    Ok(TranslationGeometry {
        va_bits: hw.va_bits,
        window_end,
        stage_one,
    })
}

fn placement_window(window_end: u64) -> Result<PhysAddrRange, DeviceOperationError> {
    let end = usize::try_from(window_end)
        .map_err(|_| prepare_error("physical address window exceeds usize"))?;
    PhysAddrRange::try_new(PhysAddr::from_usize(0), PhysAddr::from_usize(end))
        .ok_or_else(|| prepare_error("invalid physical address window"))
}

fn read_live_fdt() -> Result<SourceFdt<'static>, DeviceOperationError> {
    let phys = someboot::fdt_addr_phys()
        .ok_or_else(|| prepare_error("platform FDT physical address is unavailable"))?
        as u64;
    let bytes = someboot::fdt_bytes()
        .ok_or_else(|| prepare_error("platform FDT is unavailable or invalid"))?;
    if bytes.len() > MAX_SOURCE_DTB_SIZE {
        return Err(prepare_error("platform FDT size is out of bounds"));
    }
    // Reuse someboot's full framing, block-overlap, memreserve, token, string,
    // and `/reserved-memory` validation rather than parsing raw bytes here.
    NoMapRegions::from_fdt(bytes)
        .map_err(|_| prepare_error("platform FDT failed structural validation"))?;
    let raw = RawFdt::from_bytes(bytes)
        .map_err(|_| prepare_error("platform FDT failed structural parsing"))?;
    let reservations = collect_reservations(&raw)?;
    Ok(SourceFdt {
        bytes,
        phys,
        reservations,
    })
}

fn collect_reservations(raw: &RawFdt<'_>) -> Result<Vec<(u64, u64)>, DeviceOperationError> {
    let mut reservations = Vec::new();
    for entry in raw.memory_reservations() {
        if entry.size != 0 {
            entry
                .address
                .checked_add(entry.size)
                .ok_or_else(|| prepare_error("FDT memreserve range overflows"))?;
            reservations.push((entry.address, entry.size));
        }
    }
    for node in raw.reserved_memory() {
        if node.level() != 2 {
            continue;
        }
        if matches!(node.find_property_str("status"), Some(status) if status != "ok" && status != "okay")
        {
            continue;
        }
        if let Some(regs) = node.reg() {
            for reg in regs {
                if let Some(size) = reg.size
                    && size != 0
                {
                    reg.address
                        .checked_add(size)
                        .ok_or_else(|| prepare_error("FDT reserved-memory range overflows"))?;
                    reservations.push((reg.address, size));
                }
            }
        }
    }
    Ok(reservations)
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

fn build_target_dtb(
    source_dtb: &[u8],
    cmdline: Option<&str>,
    initrd: Option<(u64, u64)>,
) -> Result<Vec<u8>, DeviceOperationError> {
    let mut tree = EditableFdt::from_bytes(source_dtb)
        .map_err(|_| prepare_error("failed to clone live FDT"))?;
    let chosen_id = tree
        .get_by_path_id("/chosen")
        .unwrap_or_else(|| tree.add_node(tree.root_id(), Node::new("chosen")));

    let chosen = tree
        .node_mut(chosen_id)
        .ok_or_else(|| prepare_error("cloned FDT /chosen node is missing"))?;
    let to_remove: Vec<String> = chosen
        .properties()
        .iter()
        .filter(|prop| arm64_image::is_loader_chosen_property(prop.name()))
        .map(|prop| String::from(prop.name()))
        .collect();
    for name in to_remove {
        chosen.remove_property(&name);
    }

    if let Some(value) = cmdline.filter(|value| !value.is_empty()) {
        let mut data = Vec::with_capacity(value.len() + 1);
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        chosen.set_property(Property::new("bootargs", data));
    }

    if let Some((start, len)) = initrd {
        let end = start
            .checked_add(len)
            .ok_or_else(|| prepare_error("initrd end address overflows"))?;
        chosen.set_property(Property::new(
            "linux,initrd-start",
            start.to_be_bytes().to_vec(),
        ));
        chosen.set_property(Property::new(
            "linux,initrd-end",
            end.to_be_bytes().to_vec(),
        ));
    }

    let encoded = tree.encode();
    let bytes = encoded.as_ref();
    if bytes.len() > MAX_DTB_SIZE {
        return Err(prepare_error("encoded target DTB exceeds size limit"));
    }
    NoMapRegions::from_fdt(bytes)
        .map_err(|_| prepare_error("encoded target DTB failed structural validation"))?;
    let parsed = RawFdt::from_bytes(bytes)
        .map_err(|_| prepare_error("encoded target DTB failed validation"))?;
    let source_parsed = RawFdt::from_bytes(source_dtb)
        .map_err(|_| prepare_error("source DTB failed re-validation"))?;
    let preserved = parsed
        .memory_reservations()
        .map(|entry| (entry.address, entry.size))
        .eq(source_parsed
            .memory_reservations()
            .map(|entry| (entry.address, entry.size)));
    if !preserved {
        return Err(prepare_error(
            "encoded target DTB did not preserve all memory reservations",
        ));
    }
    Ok(bytes.to_vec())
}

fn allocate_and_copy_kernel(
    validated: &ValidatedArm64Image,
    image: &[u8],
    window: PhysAddrRange,
) -> Result<OwnedRegion, DeviceOperationError> {
    let page_count =
        arm64_image::allocation_pages(validated.allocation_bytes).map_err(image_error)?;
    let alignment = usize::try_from(IMAGE_ALIGNMENT)
        .map_err(|_| prepare_error("IMAGE_ALIGNMENT overflows usize"))?;
    let offset = usize::try_from(validated.header.text_offset)
        .map_err(|_| prepare_error("text_offset overflows usize"))?;

    let region = allocate_zeroed_pages(
        page_count,
        Some((alignment, offset)),
        window,
        UsageKind::Global,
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
    window: PhysAddrRange,
) -> Result<InitrdRegion, DeviceOperationError> {
    let region = allocate_and_copy_bytes(bytes, window, "initramfs")?;
    Ok(InitrdRegion {
        region,
        payload_bytes: bytes.len(),
    })
}

fn allocate_and_copy_trampoline(
    window: PhysAddrRange,
) -> Result<OwnedRegion, DeviceOperationError> {
    let code = El1::kernel_trampoline_bytes();
    if code.is_empty() || code.len() > PAGE_SIZE_4K {
        return Err(prepare_error("AArch64 handoff trampoline size is invalid"));
    }
    allocate_and_copy_bytes(code, window, "trampoline")
}

fn allocate_and_copy_bytes(
    bytes: &[u8],
    window: PhysAddrRange,
    label: &'static str,
) -> Result<OwnedRegion, DeviceOperationError> {
    if bytes.is_empty() {
        return Err(prepare_error(alloc::format!("{label} buffer is empty")));
    }
    let page_count = bytes.len().div_ceil(PAGE_SIZE_4K);
    let region = allocate_zeroed_pages(page_count, None, window, UsageKind::Global, label)?;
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
    pages.zero();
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
    Ok(OwnedRegion {
        _pages: pages,
        phys: segment.physical_start.as_usize() as u64,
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
