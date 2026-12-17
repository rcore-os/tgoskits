use core::ops::Range;

use byte_unit::{Byte, UnitType};
pub use kernutil::memory::{
    MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType, PageTableInfo,
};
use num_align::NumAlign;
use ranges_ext::*;

pub mod layout;
pub mod mmu;
pub(crate) mod no_map;
pub(crate) mod ram;
pub(crate) mod region;

pub use layout::{
    ArchLayoutConstraints, BootLayout, DirectMapWindow, LayoutError, LinearMapping, plan_layout,
};
pub use mmu::PteConfig;
pub use no_map::{NoMapError, NoMapRegions};
pub use page_table_generic::*;

use crate::{ArchTrait, DCacheOp, arch::Arch, boot_cell::BootCell, smp::cpu_area_region};

pub const KB: usize = 1024;
pub const MB: usize = 1024 * KB;
pub const GB: usize = 1024 * MB;
/// Granularity of the kernel image alias. Large leaves are selected inside it.
pub const KIMAGE_MAP_ALIGN: usize = crate::consts::PAGE_SIZE;

/// Invalid platform virtual-address geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VirtualAddressSpaceError {
    /// One of the half-open address ranges has its end below its start.
    #[error("invalid virtual-address-space range")]
    InvalidRange,
    /// The user-capable and kernel page-table ranges overlap.
    #[error("user and kernel virtual-address-space ranges overlap")]
    OverlappingRanges,
    /// CPUCFG reports an address width unsupported by the configured walker.
    #[error("unsupported virtual-address width: VALEN={valen}")]
    UnsupportedAddressWidth {
        /// Architectural VALEN value, including the sign bit.
        valen: usize,
    },
}

/// Platform-owned page-table virtual-address layout.
///
/// Direct-map windows that bypass the page-table walker are deliberately not
/// part of `kernel`. An empty `user` range means that the current build does
/// not expose a user page table even if the architecture could support one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualAddressSpaceLayout {
    user: Range<usize>,
    kernel: Range<usize>,
}

impl VirtualAddressSpaceLayout {
    /// Validates and constructs a platform layout.
    pub fn try_new(
        user: Range<usize>,
        kernel: Range<usize>,
    ) -> Result<Self, VirtualAddressSpaceError> {
        if user.start > user.end || kernel.start > kernel.end {
            return Err(VirtualAddressSpaceError::InvalidRange);
        }
        if user.start < kernel.end && kernel.start < user.end {
            return Err(VirtualAddressSpaceError::OverlappingRanges);
        }
        Ok(Self { user, kernel })
    }

    /// Returns the lower range available to a user page table.
    pub fn user(&self) -> Range<usize> {
        self.user.clone()
    }

    /// Returns the page-table-backed kernel allocation range.
    pub fn kernel(&self) -> Range<usize> {
        self.kernel.clone()
    }
}

pub(crate) fn configured_user_space(end: usize) -> Range<usize> {
    #[cfg(uspace)]
    {
        0..end
    }
    #[cfg(not(uspace))]
    {
        let _ = end;
        0..0
    }
}

static mut VM_LOAD_OFFSET: isize = 0;
static MEMORY_MAP: BootCell<MemoryMap> = BootCell::new(MemoryMap::new());

struct BootMappings {
    layout: Option<BootLayout>,
    ram: heapless::Vec<Range<usize>, MEMORY_MAP_CAPACITY>,
}

static BOOT_MAPPINGS: BootCell<BootMappings> = BootCell::new(BootMappings {
    layout: None,
    ram: heapless::Vec::new(),
});

/// Load address of the kernel start
static mut KIMAGE_START: Option<PhysAddr> = None;
/// Load address of the kernel end
static mut KIMAGE_END: PhysAddr = PhysAddr::from_usize(0);

const BOOT_INPUT_MAP_CAPACITY: usize = 512;
// Each committed subrange can split its backing range at two boundaries.
const BOOT_ALLOCATION_RANGES: usize = 3; // DTB, per-CPU areas, and page tables.
const BOOT_CONSOLE_RANGES: usize = 1;
pub(crate) const MEMORY_MAP_CAPACITY: usize =
    BOOT_INPUT_MAP_CAPACITY + 2 * (BOOT_ALLOCATION_RANGES + BOOT_CONSOLE_RANGES);

/// Bound for the final inventory, including platform resources and boot allocations.
pub const MAX_PHYS_MEMORY_REGIONS: usize = MEMORY_MAP_CAPACITY;

pub type MemoryMap = heapless::Vec<MemoryDescriptor, MEMORY_MAP_CAPACITY>;

pub(crate) fn setup_entry(
    kernel_start: PhysAddr,
    kernel_end: PhysAddr,
    kernel_start_link: VirtAddr,
) {
    unsafe {
        KIMAGE_START = Some(kernel_start);
        KIMAGE_END = kimage_reservation_end(kernel_end.as_usize()).into();

        VM_LOAD_OFFSET = kernel_start.as_usize() as isize - kernel_start_link.as_usize() as isize;
    }
}

pub fn stack_size() -> usize {
    unsafe extern "C" {
        fn STACK_SIZE();
    }
    STACK_SIZE as *const () as usize
}

/// Get the offset between virtual address and physical address of the loaded kernel image
pub fn vm_load_offset() -> isize {
    unsafe { VM_LOAD_OFFSET }
}

/// RAM 物理地址应当转换为的内核虚拟地址
pub fn __va(paddr: usize) -> *mut u8 {
    crate::arch::Arch::_va(paddr)
}

/// IO 物理地址应当转换为的内核虚拟地址
pub fn __io(paddr: usize) -> *mut u8 {
    crate::arch::Arch::_io(paddr)
}

pub fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
    crate::arch::Arch::cpu_area_phys_to_virt(paddr)
}

/// Publishes the validated boot layout and the RAM ranges used to plan it.
///
/// # Safety
///
/// The boot CPU must call this once with exclusive access before starting
/// secondary CPUs. Both the layout and its RAM ranges are immutable afterwards.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "x86_64"
))]
pub(crate) unsafe fn publish_boot_layout(layout: BootLayout, ram: &[Range<usize>]) {
    // SAFETY: the boot CPU has exclusive access until secondary startup.
    // Copy only initialized ranges into static storage before exposing the layout.
    unsafe {
        BOOT_MAPPINGS.update(|slot| {
            assert!(slot.layout.is_none(), "boot layout already published");
            slot.ram
                .extend_from_slice(ram)
                .expect("boot RAM ranges exceed capacity");
            slot.layout = Some(layout);
        });
    }
}

/// Returns the validated boot layout once the platform has published it.
pub fn boot_layout() -> Option<&'static BootLayout> {
    BOOT_MAPPINGS.layout.as_ref()
}

/// kernel image 物理地址转换为内核虚拟地址
pub(crate) fn __kimage_va(paddr: usize) -> *mut u8 {
    (paddr as isize - vm_load_offset()) as usize as *mut u8
}

pub(crate) fn __kimage_va_to_pa(vaddr: *const u8) -> usize {
    (vaddr as usize as isize + vm_load_offset()) as usize
}

/// Virtual interval covered by the kernel-image mapping.
///
/// Reverse conversion must classify by this exact interval instead of a
/// `VA >= VM_LOAD_ADDRESS` threshold: a high RAM direct-map address may lie
/// above the image load address without belonging to the image.
pub fn kimage_va_range() -> core::ops::Range<usize> {
    // The inherited EFI handoff entry classifies addresses before
    // `setup_entry()` publishes the image bounds. Nothing can be image-backed
    // at that point, so fall back to the direct-map rules instead of treating
    // the missing bounds as a failure.
    let Some(start) = (unsafe { KIMAGE_START }) else {
        return 0..0;
    };
    let end = unsafe { KIMAGE_END };
    let range =
        kimage_mapping_cover(start.as_usize()..end.as_usize()).expect("invalid image extent");
    __kimage_va(range.start) as usize..__kimage_va(range.end) as usize
}

pub fn memory_map() -> &'static [MemoryDescriptor] {
    MEMORY_MAP.as_slice()
}

pub fn dcache_range(op: DCacheOp, addr: *const u8, size: usize) {
    Arch::dcache_range(op, addr as _, size);
}

pub fn dma_coherent_before_map_uncached(addr: *const u8, size: usize) {
    Arch::dma_coherent_before_map_uncached(addr as _, size);
}

pub fn dma_coherent_before_unmap_uncached(addr: *const u8, size: usize) {
    Arch::dma_coherent_before_unmap_uncached(addr as _, size);
}

pub fn dma_coherent_after_mapping_update() {
    Arch::dma_coherent_after_mapping_update();
}

/// 物理RAM实际转换为的内核虚拟地址
pub fn phys_to_virt(paddr: usize) -> *mut u8 {
    if mmu::is_kernel_relocated() {
        if let Some(layout) = boot_layout() {
            // The image and CPU-area windows take precedence over the direct
            // map because their physical bytes are covered by both.
            return layout
                .phys_to_virt(paddr)
                .map_or_else(|| __va(paddr), |vaddr| vaddr as *mut u8);
        }
        if kimage_range().contains(&paddr) {
            __kimage_va(paddr)
        } else if cpu_area_region().contains(&paddr) {
            cpu_area_phys_to_virt(paddr)
        } else {
            __va(paddr)
        }
    } else if cfg!(target_arch = "loongarch64") {
        #[cfg(all(efi, target_arch = "loongarch64"))]
        if crate::arch::efi::preparing_native() {
            return paddr as *mut u8;
        }
        __va(paddr)
    } else {
        paddr as *mut u8
    }
}

/// Converts one kernel virtual address back to physical memory.
///
/// After relocation only the planned image, CPU-area and direct-map windows
/// are accepted. The direct-map window spans sparse-RAM holes, so a result is
/// returned only when the physical address belongs to an actual RAM range.
/// Vmalloc, MMIO, unplanned high addresses and direct-map holes return `None`
/// instead of having the direct-map offset subtracted from them.
pub fn try_virt_to_phys(vaddr: *const u8) -> Option<usize> {
    if !mmu::is_kernel_relocated() {
        return Some(vaddr as usize);
    }
    if let Some(layout) = boot_layout() {
        // `BootLayout::virt_to_phys()` is only a window transform. Check the
        // result against the authoritative RAM ranges so a VA in a sparse-RAM
        // hole is not handed to DMA or cache-maintenance code as a mapping.
        return layout.virt_to_phys_in_ram(vaddr as usize, &BOOT_MAPPINGS.ram);
    }
    Some(crate::arch::Arch::virt_to_phys(vaddr))
}

/// Converts one kernel virtual address back to physical memory.
///
/// This is the existing infallible fast path: addresses outside every planned
/// mapping retain the pre-MMU identity meaning. Callers that need to reject an
/// unmapped address use [`try_virt_to_phys`].
pub fn virt_to_phys(vaddr: *const u8) -> usize {
    try_virt_to_phys(vaddr).unwrap_or(vaddr as usize)
}

pub(crate) fn _fixmap_io(paddr: usize) -> *mut u8 {
    if mmu::is_kernel_relocated() || cfg!(target_arch = "loongarch64") {
        __io(paddr)
    } else {
        paddr as *mut u8
    }
}

/// Gives the boot CPU exclusive access to amend the physical resource map.
///
/// # Safety
/// Call on the boot CPU before publishing RAM to the runtime allocator. The callback must
/// not access the map through any other path, including via diagnostics.
pub(crate) unsafe fn update_boot_memory_map<R>(f: impl FnOnce(&mut MemoryMap) -> R) -> R {
    // SAFETY: the caller guarantees exclusive access throughout the callback.
    unsafe { MEMORY_MAP.update(f) }
}

fn check_required_memory(
    map: &[MemoryDescriptor],
    excluded: &NoMapRegions,
) -> Result<(), NoMapError> {
    for descriptor in map {
        if matches!(
            descriptor.memory_type,
            MemoryType::KImage
                | MemoryType::PerCpuData
                | MemoryType::BootData
                | MemoryType::ReclaimableInitramfs
                | MemoryType::BootReclaimable
                | MemoryType::FirmwareRuntime
        ) {
            let end = descriptor
                .physical_start
                .checked_add(descriptor.size_in_bytes)
                .ok_or(NoMapError::InvalidRange)?;
            excluded.ensure_mappable(descriptor.physical_start..end)?;
        }
    }
    Ok(())
}

impl ram::BootAllocations {
    fn validate(&self, map: &MemoryMap) -> Result<(), NoMapError> {
        // A DTB copy occupies whole pages even when the blob ends mid-page.
        // Each claim can leave at most two fragments. Only the used prefix
        // of the table arena will be claimed, so its tail costs no extra edit.
        let count = 2 + usize::from(self.fdt.is_some());
        if map.len() + 2 * count > map.capacity() {
            return Err(NoMapError::Capacity);
        }
        let fdt = self.fdt.clone().map(no_map::page_range).transpose()?;
        let mut previous_end = 0;
        for pages in fdt.iter().chain([&self.percpu, &self.tables]) {
            if pages.is_empty()
                || !pages.start.is_multiple_of(crate::consts::PAGE_SIZE)
                || !pages.end.is_multiple_of(crate::consts::PAGE_SIZE)
                || pages.start < previous_end
                || !covers_range(map, pages, MemoryType::Free)
            {
                return Err(NoMapError::ReservationConflict);
            }
            previous_end = pages.end;
        }
        Ok(())
    }

    fn claim_data(&self, map: &mut MemoryMap) {
        if let Some(fdt) = self.fdt.clone() {
            insert_memory_descriptor(
                map,
                MemoryDescriptor::new_with_range_aligned(
                    fdt,
                    MemoryType::BootData,
                    crate::consts::PAGE_SIZE,
                ),
            )
            .expect("preflight checked the FDT copy");
        }
        insert_memory_descriptor(
            map,
            MemoryDescriptor::new_with_range(self.percpu.clone(), MemoryType::PerCpuData),
        )
        .expect("preflight checked the CPU areas");
    }
}

fn begin_early_allocation(plan: ram::BootAllocations) {
    print_memory_map();
    // SAFETY: requests are frozen and the boot CPU owns the inventory.
    unsafe { MEMORY_MAP.update(|map| plan.claim_data(map)) };
    crate::fdt::save_fdt(plan.fdt);
    crate::smp::initialize_cpu_areas(plan.cpus, plan.percpu);
    ram::init(plan.tables);
}

fn finish_table_allocation(map: &mut MemoryMap, used: Range<usize>) {
    // Ram only allocates from the preflighted table arena. Its unused tail
    // has remained Free throughout, with no runtime allocator active yet.
    if !used.is_empty() {
        insert_memory_descriptor(
            map,
            MemoryDescriptor::new_with_range(used, MemoryType::BootData),
        )
        .expect("preflight checked the table arena");
    }
    map.sort_unstable_by_key(|entry| entry.physical_start);
}

/// Capture platform state once, before any attempt to exit firmware services.
pub(crate) struct BootPlatform {
    #[cfg(target_arch = "x86_64")]
    lapic: usize,
    cpus: crate::smp::BootCpuLayout,
    #[cfg(target_arch = "loongarch64")]
    inputs: crate::arch::BootMappingInputs,
}

impl BootPlatform {
    pub(crate) fn capture(
        _source: crate::source::BootSource,
        cpus: crate::smp::BootCpuLayout,
    ) -> Result<Self, NoMapError> {
        Ok(Self {
            #[cfg(target_arch = "x86_64")]
            lapic: crate::arch::lapic_address(),
            cpus,
            #[cfg(target_arch = "loongarch64")]
            inputs: crate::arch::boot_mapping_inputs(_source)?,
        })
    }

    fn fixed_ram(&self) -> Option<Range<usize>> {
        #[cfg(target_arch = "x86_64")]
        {
            Some(crate::arch::LOW_RAM)
        }
        #[cfg(target_arch = "loongarch64")]
        {
            self.inputs.fixed_ram()
        }
        #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
        {
            None
        }
    }

    fn reserve(&self, _map: &mut MemoryMap, _excluded: &NoMapRegions) -> Result<(), NoMapError> {
        #[cfg(target_arch = "x86_64")]
        crate::arch::reserve_fixed_resources(_map, _excluded, self.lapic, self.cpus.count)?;
        #[cfg(target_arch = "loongarch64")]
        crate::arch::reserve_fixed_resources(_map, &self.inputs)?;
        Ok(())
    }
}

fn reservation_error(error: RangeError<MemoryDescriptor>) -> NoMapError {
    match error {
        RangeError::Capacity => NoMapError::Capacity,
        RangeError::Conflict { .. } => NoMapError::ReservationConflict,
    }
}

/// Adds a platform-owned interval after firmware ownership and no-map
/// exclusions have been recorded. RAM reservations may only clip free RAM.
#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
pub(crate) fn reserve_platform_region(
    map: &mut MemoryMap,
    region: MemoryDescriptor,
) -> Result<(), NoMapError> {
    let range = region.range();
    if range.is_empty() {
        return Err(NoMapError::InvalidRange);
    }
    if region.memory_type == MemoryType::Mmio {
        // Fixed MMIO has hardware backing even when omitted from the map.
        // Existing firmware-owned device memory keeps its original attributes.
        if map
            .iter()
            .any(|entry| overlaps(&entry.range(), &range) && entry.memory_type != MemoryType::Free)
        {
            if map.iter().any(|entry| {
                entry.mapping.cache() == Some(MemoryCache::Device)
                    && entry.physical_start <= range.start
                    && entry.range().end >= range.end
            }) {
                return Ok(());
            }
            return Err(NoMapError::ReservationConflict);
        }
        insert_memory_descriptor(map, region).map_err(reservation_error)?;
    } else {
        // Low-memory policy covers only the free fragments. Firmware holes
        // have no implicit RAM backing and must stay absent.
        let mut index = 0;
        while index < map.len() {
            let entry = &map[index];
            if entry.memory_type == MemoryType::Free && overlaps(&entry.range(), &range) {
                let original = entry.range();
                let start = original.start.max(range.start);
                let end = original.end.min(range.end);
                let trailing =
                    (end < original.end).then(|| entry.clone_with_range(end..original.end));
                let leading =
                    (original.start < start).then(|| entry.clone_with_range(original.start..start));
                map[index] = region.clone_with_range(start..end);
                for fragment in [leading, trailing].into_iter().flatten() {
                    map.push(fragment).map_err(|_| NoMapError::Capacity)?;
                }
            }
            index += 1;
        }
    }
    Ok(())
}

/// Get the physical range of the kernel image
pub(crate) fn kimage_range() -> core::ops::Range<usize> {
    unsafe {
        let Some(start) = KIMAGE_START else {
            panic!("Kernel image start is not set");
        };
        let end = KIMAGE_END;
        start.as_usize()..end.as_usize()
    }
}

/// Physical range covered by the boot page-table KImage mapping.
pub(crate) fn kimage_mapping_range() -> Range<usize> {
    kimage_mapping_cover(kimage_range()).expect("invalid kernel image mapping range")
}

fn kimage_mapping_cover(range: Range<usize>) -> Result<Range<usize>, NoMapError> {
    // A writable, executable alias must never extend into adjacent firmware
    // or device pages, even if they would complete a large page.
    if !range.start.is_multiple_of(KIMAGE_MAP_ALIGN) {
        return Err(NoMapError::InvalidRange);
    }
    no_map::page_range(range)
}

fn kimage_reservation_end(end: usize) -> usize {
    end.align_up(crate::consts::PAGE_SIZE)
}

fn kimage_descriptor(range: Range<usize>) -> MemoryDescriptor {
    MemoryDescriptor::new_with_range(
        range.start..kimage_reservation_end(range.end),
        MemoryType::KImage,
    )
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn kimage_is_initialized() -> bool {
    // SAFETY: primary setup publishes these immutable image bounds before
    // starting other CPUs. The EFI entry can query them before publication.
    let image_start = unsafe { KIMAGE_START };
    image_start.is_some()
}

/// Validates the physical extent of the mandatory kernel and per-CPU mappings.
pub(crate) fn required_boot_mappings(
    excluded: &NoMapRegions,
    range: Range<usize>,
    percpu: Range<usize>,
) -> Result<Range<usize>, NoMapError> {
    let kernel = kimage_mapping_cover(range)?;
    excluded.ensure_mappable(kernel.clone())?;
    if percpu.start > percpu.end {
        return Err(NoMapError::InvalidRange);
    }
    if !percpu.is_empty() {
        excluded.ensure_mappable(percpu)?;
    }
    Ok(kernel)
}

pub fn page_size() -> usize {
    unsafe extern "C" {
        static PAGE_SIZE: usize;
    }
    core::ptr::addr_of!(PAGE_SIZE) as usize
}

pub(crate) fn print_memory_map() {
    println!("Memory Map:");

    for desc in memory_map().iter() {
        let fmt = Byte::from(desc.size_in_bytes).get_appropriate_unit(UnitType::Binary);
        println!(
            "  {} {:>#016x} - {:>#016x} ({:#.2})",
            desc.memory_type,
            desc.physical_start,
            desc.physical_start + desc.size_in_bytes,
            fmt
        );
    }
}

pub(crate) fn add_memory_descriptor(
    desc: MemoryDescriptor,
) -> Result<(), RangeError<MemoryDescriptor>> {
    unsafe { MEMORY_MAP.update(|mem| insert_memory_descriptor(mem, desc)) }
}

pub(crate) fn insert_memory_descriptor(
    map: &mut MemoryMap,
    mut desc: MemoryDescriptor,
) -> Result<(), RangeError<MemoryDescriptor>> {
    let range = desc.range();
    if let Some(neighbor) = map.iter().find(|entry| {
        let existing = entry.range();
        entry.mergeable(&desc) && existing.end >= range.start && range.end >= existing.start
    }) {
        // Cover an existing slot so merge_add can reuse it on a full map.
        let existing = neighbor.range();
        desc = desc.clone_with_range(range.start.min(existing.start)..range.end.max(existing.end));
    }
    map.merge_add(desc)
}

/// A checked physical mapping change. Dropping it preserves existing ownership.
pub(crate) struct BootMmioReservation<'a> {
    map: &'a mut MemoryMap,
    desc: Option<MemoryDescriptor>,
    fragments: heapless::Vec<MemoryDescriptor, 2>,
}

/// An ordered candidate inventory over an existing map and a checked UART edit.
#[derive(Clone, Copy)]
pub(crate) struct BootMapView<'a> {
    map: &'a [MemoryDescriptor],
    edit: Option<(&'a MemoryDescriptor, &'a [MemoryDescriptor])>,
}

impl<'a> BootMapView<'a> {
    pub(crate) fn new(map: &'a [MemoryDescriptor]) -> Self {
        Self { map, edit: None }
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = &'a MemoryDescriptor> + Clone {
        let pages = self.edit.map(|(region, _)| region.range());
        let ordered = self.map;
        let prefix_len = pages.as_ref().map_or(ordered.len(), |pages| {
            ordered.partition_point(|entry| entry.range().end <= pages.start)
        });
        let suffix_start = pages.as_ref().map_or(ordered.len(), |pages| {
            ordered.partition_point(|entry| entry.physical_start < pages.end)
        });
        let (device, fragments) = self.edit.map_or((None, &[][..]), |(region, fragments)| {
            (Some(region), fragments)
        });
        let start = device.map_or(0, |entry| entry.physical_start);
        ordered[..prefix_len]
            .iter()
            .chain(
                fragments
                    .iter()
                    .filter(move |entry| entry.physical_start < start),
            )
            .chain(device)
            .chain(
                fragments
                    .iter()
                    .filter(move |entry| entry.physical_start >= start),
            )
            .chain(&ordered[suffix_start..])
    }
}

impl BootMmioReservation<'_> {
    pub(crate) fn candidate(&self) -> BootMapView<'_> {
        BootMapView {
            map: self.map,
            edit: self
                .desc
                .as_ref()
                .map(|desc| (desc, self.fragments.as_slice())),
        }
    }

    pub(crate) fn commit(self) {
        let Some(desc) = self.desc else {
            return;
        };
        let pages = desc.range();
        self.map.retain(|entry| !overlaps(&entry.range(), &pages));
        self.map.extend(self.fragments);
        self.map.push(desc).expect("prechecked boot MMIO capacity");
        self.map.sort_unstable_by_key(|entry| entry.physical_start);
    }
}

pub(crate) fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Coalesces temporary RAM aliases after no-map pages have been split out.
#[cfg(any(not(target_arch = "loongarch64"), test))]
pub(crate) fn visit_boot_ram<'a, E: From<NoMapError>>(
    map: impl IntoIterator<Item = &'a MemoryDescriptor>,
    mut visit: impl FnMut(Range<usize>, MemoryMapping) -> Result<(), E>,
) -> Result<(), E> {
    let mut pending: Option<(Range<usize>, MemoryMapping)> = None;
    for region in map {
        if region.mapping == MemoryMapping::NoMap
            || region.mapping.cache() == Some(MemoryCache::Device)
        {
            continue;
        }
        let policy = if region.memory_type == MemoryType::FirmwareRuntime {
            region.mapping
        } else {
            // The early identity mapping can carry executable bootstrap code.
            MemoryType::Reserved.default_mapping()
        };
        let range = region.range();
        if let Some((previous, previous_policy)) = pending.as_mut()
            && previous.end == range.start
            && *previous_policy == policy
        {
            previous.end = range.end;
            continue;
        }
        if let Some((previous, previous_policy)) = pending.replace((range, policy)) {
            visit(previous, previous_policy)?;
        }
    }
    if let Some((last, policy)) = pending {
        visit(last, policy)?;
    }
    Ok(())
}

/// Boot-time authorization after checking the original firmware resources.
pub(crate) enum EarlyMmioAuthorization {
    OutsideRam,
    ConfirmedDevice,
}

/// Checks physical conflicts and capacity before the device is accessed.
/// A window already recorded as MMIO needs no map update.
pub(crate) fn prepare_boot_mmio(
    map: &mut MemoryMap,
    desc: MemoryDescriptor,
    authorization: EarlyMmioAuthorization,
) -> Result<BootMmioReservation<'_>, RangeError<MemoryDescriptor>> {
    let pages = desc.range();
    if covers_range(map, &pages, MemoryType::Mmio) {
        return Ok(BootMmioReservation {
            map,
            desc: None,
            fragments: heapless::Vec::new(),
        });
    }
    let mut fragments = heapless::Vec::<MemoryDescriptor, 2>::new();
    let mut replaced = 0;
    for entry in map.iter().filter(|entry| overlaps(&entry.range(), &pages)) {
        let range = entry.range();
        let authorized = match entry.memory_type {
            MemoryType::Mmio => true,
            MemoryType::Free => matches!(authorization, EarlyMmioAuthorization::ConfirmedDevice),
            _ => false,
        };
        if !authorized {
            return Err(RangeError::Conflict {
                new: desc,
                existing: entry.clone(),
            });
        }
        replaced += 1;
        // Disjoint descriptors can leave at most two fragments at the edges.
        for fragment in [range.start..pages.start, pages.end..range.end] {
            if !fragment.is_empty() {
                fragments
                    .push(entry.clone_with_range(fragment))
                    .expect("disjoint map ranges");
            }
        }
    }
    if map.len() - replaced + fragments.len() + 1 > map.capacity() {
        return Err(RangeError::Capacity);
    }
    Ok(BootMmioReservation {
        map,
        desc: Some(desc),
        fragments,
    })
}

/// Requires complete page coverage by an existing, disjoint descriptor.
pub(crate) fn covers_range(
    map: &[MemoryDescriptor],
    pages: &Range<usize>,
    memory_type: MemoryType,
) -> bool {
    let mut entries = map.iter().filter(|entry| overlaps(&entry.range(), pages));
    let Some(entry) = entries.next() else {
        return false;
    };
    let range = entry.range();
    entry.memory_type == memory_type
        && range.start <= pages.start
        && pages.end <= range.end
        && entries.next().is_none()
}

fn reserve_fdt_layout(
    map: &mut MemoryMap,
    fdt: &fdt_raw::Fdt<'_>,
    archive: Option<crate::boot_payload::InitramfsRange>,
) -> Result<(NoMapRegions, Option<crate::boot_payload::InitramfsRange>), NoMapError> {
    let excluded = crate::fdt::reserve_static_memory(map, fdt)?;
    let archive = archive
        .map(|archive| crate::fdt::reserve_fdt_initramfs(map, archive))
        .transpose()?;
    Ok((excluded, archive))
}

fn plan_archive(
    map: &mut MemoryMap,
    excluded: &NoMapRegions,
    archive: Option<crate::boot_payload::InitramfsRange>,
    platform: &BootPlatform,
) -> Result<Option<crate::boot_payload::InitramfsRange>, NoMapError> {
    let Some(mut archive) = archive.or_else(crate::boot_payload::pending_archive) else {
        return Ok(None);
    };
    excluded.ensure_mappable(archive.start..archive.end)?;
    let complete = crate::boot_payload::archive_pages(archive);
    let fixed = platform.fixed_ram();
    archive.reclaimable = false;
    if let Some(pages) = complete {
        let range = pages.start as usize..pages.end().ok_or(NoMapError::InvalidRange)? as usize;
        excluded.ensure_mappable(range.clone())?;
        if !fixed.as_ref().is_some_and(|fixed| overlaps(fixed, &range)) {
            set_archive_ownership(map, range, MemoryType::ReclaimableInitramfs)?;
            archive.reclaimable = true;
        }
    }
    // A subsequent receiver retires BootData on takeover. Preserve a blocked
    // archive as Reserved, including its partial pages, across that handoff.
    if !archive.reclaimable
        && fixed.is_some_and(|fixed| overlaps(&fixed, &(archive.start..archive.end)))
    {
        set_archive_ownership(
            map,
            no_map::page_range(archive.start..archive.end)?,
            MemoryType::Reserved,
        )?;
    }
    Ok(Some(archive))
}

fn set_archive_ownership(
    map: &mut MemoryMap,
    pages: Range<usize>,
    kind: MemoryType,
) -> Result<(), NoMapError> {
    let start = pages.start;
    let end = pages.end;
    let mut covered = 0;
    let mut fragments = heapless::Vec::<_, 2>::new();
    for entry in map
        .iter_mut()
        .filter(|entry| overlaps(&entry.range(), &(start..end)))
    {
        if !matches!(
            entry.memory_type,
            MemoryType::Reserved | MemoryType::BootData
        ) {
            return Err(NoMapError::ReservationConflict);
        }
        let range = entry.range();
        let first = range.start.max(start);
        let last = range.end.min(end);
        if range.start < first {
            fragments
                .push(entry.clone_with_range(range.start..first))
                .map_err(|_| NoMapError::ReservationConflict)?;
        }
        if last < range.end {
            fragments
                .push(entry.clone_with_range(last..range.end))
                .map_err(|_| NoMapError::ReservationConflict)?;
        }
        *entry = entry.clone_with_range(first..last);
        entry.memory_type = kind;
        covered += last - first;
    }
    if covered != end - start {
        return Err(NoMapError::ReservationConflict);
    }
    for fragment in fragments {
        map.push(fragment).map_err(|_| NoMapError::Capacity)?;
    }
    Ok(())
}

/// Validated mapping requests carried across the handoff boundary.
pub(crate) struct BootMappingMemory {
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    pub(crate) uart: Option<MemoryDescriptor>,
    pub(crate) mappings: mmu::MappingPlan,
}

#[derive(Debug)]
pub(crate) struct PreparedBootMemory {
    pub(crate) mappings: mmu::MappingPlan,
    pub(crate) allocations: ram::BootAllocations,
    pub(crate) archive: Option<crate::boot_payload::InitramfsRange>,
}

impl PreparedBootMemory {
    pub(crate) fn activate_allocations(self) -> BootMappingMemory {
        let memory = BootMappingMemory {
            #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
            uart: None,
            mappings: self.mappings,
        };
        begin_early_allocation(self.allocations);
        memory
    }
}

pub(crate) fn prepare_boot_memory(
    map: &mut MemoryMap,
    fdt: Option<&fdt_raw::Fdt<'_>>,
    kernel: Range<usize>,
    boot_reservations: impl IntoIterator<Item = MemoryDescriptor>,
    archive: Option<crate::boot_payload::InitramfsRange>,
    platform: &BootPlatform,
    select_free_range: impl FnOnce(
        &mut MemoryMap,
        &NoMapRegions,
        Range<usize>,
        &mut mmu::MappingPlan,
    ) -> Result<ram::BootAllocations, NoMapError>,
) -> Result<PreparedBootMemory, NoMapError> {
    for reservation in boot_reservations {
        insert_memory_descriptor(map, reservation).map_err(reservation_error)?;
    }
    let (excluded, archive) = if let Some(fdt) = fdt {
        reserve_fdt_layout(map, fdt, archive)?
    } else {
        (NoMapRegions::current()?, None)
    };
    let archive = plan_archive(map, &excluded, archive, platform)?;
    insert_memory_descriptor(map, kimage_descriptor(kernel.clone())).map_err(reservation_error)?;
    let kernel = required_boot_mappings(&excluded, kernel, 0..0)?;
    check_required_memory(map, &excluded)?;
    map.sort_unstable_by_key(|entry| entry.physical_start);
    excluded.apply(map)?;
    platform.reserve(map, &excluded)?;
    map.sort_unstable_by_key(|entry| entry.physical_start);
    if map.len() > BOOT_INPUT_MAP_CAPACITY {
        return Err(NoMapError::Capacity);
    }
    // SAFETY: the boot CPU is preparing a single candidate. EFI drops a
    // rejected candidate before obtaining and validating another map key.
    let mut mappings = unsafe { mmu::MappingPlan::acquire() }?;
    let allocations = select_free_range(map, &excluded, kernel, &mut mappings)?;
    allocations.validate(map)?;
    Ok(PreparedBootMemory {
        mappings,
        allocations,
        archive,
    })
}

pub fn virtual_address_space() -> Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError> {
    Arch::virtual_address_space()
}

/// # Safety
/// Boot CPU only, after installing its own stack, page tables, exception vectors
/// and CPU-local area, before publishing platform RAM lists or starting SMP.
/// No earlier `memory_map()` borrow may remain reachable across this mutation.
#[cfg(all(efi, target_arch = "loongarch64"))]
pub unsafe fn complete_boot_takeover() {
    // SAFETY: forwarded from the platform's boot CPU takeover contract.
    unsafe { crate::handoff::received::loongarch64::complete_takeover() };
}
#[cfg(not(all(efi, target_arch = "loongarch64")))]
/// # Safety
/// Same early-boot boundary as the inherited EFI implementation.
pub unsafe fn complete_boot_takeover() {}

#[cfg(test)]
mod tests {
    use EarlyMmioAuthorization::{ConfirmedDevice, OutsideRam};

    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn archive_reclamation_obeys_fixed_ram_across_efi_retries() {
        use crate::boot_payload::{self, InitramfsRange};
        let platform = BootPlatform {
            lapic: 0xfee0_0000,
            cpus: crate::smp::BootCpuLayout::test_layout(4096),
        };
        let excluded = NoMapRegions::default();
        let boundary = crate::arch::LOW_RAM.end;
        let start = boundary - 4096;
        let end = boundary + 4096;
        // A page starting exactly at the boundary remains reclaimable.
        let mut normal = MemoryMap::new();
        let high = boundary..end;
        normal
            .push(MemoryDescriptor::new_with_range(
                high.clone(),
                MemoryType::BootData,
            ))
            .unwrap();
        let eligible = InitramfsRange {
            start: boundary,
            end,
            reclaimable: true,
        };
        let allowed = plan_archive(&mut normal, &excluded, Some(eligible), &platform)
            .unwrap()
            .unwrap();
        assert!(covers_range(
            &normal,
            &high,
            MemoryType::ReclaimableInitramfs
        ));
        assert_eq!(
            boot_payload::archive_pages(allowed),
            Some(crate::boot_resources::PhysicalRange::new(
                boundary as u64,
                4096
            ))
        );

        boot_payload::stage_uefi(start, end);
        let mut map = MemoryMap::new();
        map.push(MemoryDescriptor::new_with_range(
            start..end,
            MemoryType::BootData,
        ))
        .unwrap();
        let mut guard = NoMapRegions::default();
        guard.insert(start..boundary).unwrap();
        assert!(matches!(
            plan_archive(&mut map, &guard, None, &platform),
            Err(NoMapError::MappingConflict { .. })
        ));
        let mut rejected = map.clone();
        let first = plan_archive(&mut rejected, &excluded, None, &platform).unwrap();
        assert!(!first.unwrap().reclaimable);
        assert_eq!(boot_payload::boot_range(), None);
        assert_eq!(boot_payload::staged_uefi(), Some((start, end)));
        assert!(boot_payload::pending_archive().unwrap().reclaimable);
        let candidate = plan_archive(&mut map, &excluded, None, &platform).unwrap();
        platform.reserve(&mut map, &excluded).unwrap();
        assert!(
            !map.iter()
                .any(|entry| entry.memory_type == MemoryType::ReclaimableInitramfs),
            "archive crossing the low RAM boundary must stay reserved"
        );
        assert!(covers_range(&map, &(start..end), MemoryType::Reserved));
        let accepted = candidate.unwrap();
        assert_eq!(
            accepted,
            InitramfsRange {
                start,
                end,
                reclaimable: false
            }
        );
        boot_payload::publish(accepted);
        assert_eq!(boot_payload::staged_uefi(), None);
        // SAFETY: this is the only test publishing and consuming a boot archive.
        let owner = unsafe { boot_payload::take_boot_initramfs() }.unwrap();
        assert_eq!(owner.range(), accepted);
        assert!(unsafe { boot_payload::take_boot_initramfs() }.is_none());
        assert_eq!(owner.finish(), None);
    }

    #[test]
    fn existing_mmio_window_needs_no_spare_descriptors() {
        let mut map = MemoryMap::new();
        map.push(MemoryDescriptor::new_with_range(
            0x1000..0x4000,
            MemoryType::Mmio,
        ))
        .unwrap();
        while map.len() < map.capacity() {
            let start = (map.len() + 4) * 0x1000;
            map.push(MemoryDescriptor::new_with_range(
                start..start + 0x1000,
                MemoryType::Reserved,
            ))
            .unwrap();
        }
        let before = map.clone();
        let uart = MemoryDescriptor::new_with_range(0x2000..0x3000, MemoryType::Mmio);

        prepare_boot_mmio(&mut map, uart, OutsideRam)
            .expect("existing ownership needs no new descriptors")
            .commit();
        assert_eq!(map, before);
    }

    #[test]
    fn confirmed_console_replaces_only_the_mmio_window_of_free_ram() {
        let mmio = MemoryDescriptor::new_with_range(0x2000..0x3000, MemoryType::Mmio);
        let left = MemoryDescriptor::new_with_range(0x1000..0x2000, MemoryType::Free);
        let right = MemoryDescriptor::new_with_range(0x3000..0x4000, MemoryType::Free);
        let ordinary_ram = MemoryDescriptor::new_with_range(0x5000..0x6000, MemoryType::Free);
        let mut map = MemoryMap::new();
        map.push(MemoryDescriptor::new_with_range(
            0x1000..0x4000,
            MemoryType::Free,
        ))
        .unwrap();
        map.push(ordinary_ram.clone()).unwrap();

        // Reserving the middle page leaves no bank large enough for both
        // the CPU area and the root table. The fallback must see intact RAM.
        let select = |view: BootMapView<'_>| {
            ram::select_boot_allocations(
                view.iter(),
                &NoMapRegions::default(),
                None,
                crate::smp::BootCpuLayout::test_layout(0x1000),
                Ok,
            )
        };
        let before = map.clone();
        {
            let edit = prepare_boot_mmio(&mut map, mmio.clone(), ConfirmedDevice).unwrap();
            assert!(matches!(
                select(edit.candidate()),
                Err(NoMapError::Capacity)
            ));
        }
        assert_eq!(map, before);
        let fallback = select(BootMapView::new(&map)).unwrap();
        assert_eq!(fallback.tables.start, mmio.physical_start);

        prepare_boot_mmio(&mut map, mmio.clone(), ConfirmedDevice)
            .unwrap()
            .commit();
        map.sort_unstable_by_key(|entry| entry.physical_start);
        assert_eq!(map.as_slice(), &[left, mmio, right, ordinary_ram]);
        assert!(
            map.iter()
                .filter(|entry| entry.memory_type == MemoryType::Free)
                .all(|entry| { !overlaps(&entry.range(), &(0x2000..0x3000)) })
        );
    }

    #[test]
    fn confirmed_console_preserves_reservations_covering_registers_or_sharing_the_page() {
        let page = MemoryDescriptor::new_with_range(0x2000..0x3000, MemoryType::Mmio);
        let uart = MemoryDescriptor::new_with_range(0x2000..0x2100, MemoryType::Reserved);
        let mut map = MemoryMap::new();
        map.push(uart).unwrap();
        let mut shared = map.clone();
        shared
            .push(MemoryDescriptor::new_with_range(
                0x2800..0x2900,
                MemoryType::Reserved,
            ))
            .unwrap();
        for mut map in [map, shared] {
            let before = map.clone();
            assert!(matches!(
                prepare_boot_mmio(&mut map, page.clone(), ConfirmedDevice),
                Err(RangeError::Conflict { .. })
            ));
            assert_eq!(map, before);
        }
    }

    #[test]
    fn confirmed_console_preserves_boot_ownership() {
        let mmio = MemoryDescriptor::new_with_range(0x2000..0x3000, MemoryType::Mmio);
        for kind in [
            MemoryType::KImage,
            MemoryType::BootData,
            MemoryType::BootReclaimable,
            MemoryType::PerCpuData,
        ] {
            let protected = MemoryDescriptor::new_with_range(0x2000..0x3000, kind);
            let mut map = MemoryMap::new();
            map.push(protected.clone()).unwrap();
            assert!(matches!(
                prepare_boot_mmio(&mut map, mmio.clone(), ConfirmedDevice),
                Err(RangeError::Conflict { new, existing }) if new == mmio && existing == protected
            ));
            assert_eq!(map.as_slice(), &[protected]);
        }
    }

    #[test]
    fn loongarch_console_mmio_inside_reserved_keeps_map_unchanged() {
        let reserved =
            MemoryDescriptor::new_with_range(0x0ee0_0000..0x2000_0000, MemoryType::Reserved);
        let boot_data =
            MemoryDescriptor::new_with_range(0x2000_0000..0x2001_0000, MemoryType::BootData);
        let console_mmio =
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_1000, MemoryType::Mmio);

        let mut map = MemoryMap::new();
        for descriptor in [reserved.clone(), boot_data.clone()] {
            insert_memory_descriptor(&mut map, descriptor).unwrap();
        }
        let before = map.clone();

        assert!(covers_range(
            &map,
            &console_mmio.range(),
            MemoryType::Reserved
        ));

        assert_eq!(map.as_slice(), before.as_slice());
        assert!(map.iter().any(|descriptor| descriptor == &reserved));
        assert!(map.iter().any(|descriptor| descriptor == &boot_data));

        assert!(matches!(
            insert_memory_descriptor(&mut map, console_mmio),
            Err(RangeError::Conflict { .. })
        ));
        assert_eq!(map.as_slice(), before.as_slice());
    }

    #[test]
    fn loongarch_console_mmio_insertion_only_accepts_reserved_coverage() {
        let reserved =
            MemoryDescriptor::new_with_range(0x1fd0_0000..0x1fe0_0000, MemoryType::Reserved);
        let uncovered_mmio =
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_1000, MemoryType::Mmio);
        let mut map = MemoryMap::new();
        insert_memory_descriptor(&mut map, reserved).unwrap();

        assert!(!covers_range(
            &map,
            &uncovered_mmio.range(),
            MemoryType::Reserved
        ));
        prepare_boot_mmio(&mut map, uncovered_mmio.clone(), OutsideRam)
            .unwrap()
            .commit();
        assert!(map.iter().any(|descriptor| descriptor == &uncovered_mmio));

        let overlapping_mmio =
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_1000, MemoryType::Mmio);
        for protected in [
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_0800, MemoryType::Reserved),
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_1000, MemoryType::Free),
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_1000, MemoryType::KImage),
            MemoryDescriptor::new_with_range(0x1fe0_0000..0x1fe0_1000, MemoryType::BootData),
        ] {
            let mut map = MemoryMap::new();
            insert_memory_descriptor(&mut map, protected).unwrap();
            let before = map.clone();

            assert!(!covers_range(
                &map,
                &overlapping_mmio.range(),
                MemoryType::Reserved,
            ));
            assert!(matches!(
                prepare_boot_mmio(&mut map, overlapping_mmio.clone(), OutsideRam,),
                Err(RangeError::Conflict { .. })
            ));
            assert_eq!(map.as_slice(), before.as_slice());
        }
    }

    #[test]
    fn kimage_mapping_and_reservation_stop_before_adjacent_pages() {
        let page = crate::consts::PAGE_SIZE;
        let start = 0xf85d_e000;
        let image_end = start + 0x4b2_345;
        let reserved_end = kimage_reservation_end(image_end);
        let mut excluded = NoMapRegions::default();
        excluded.insert(reserved_end..reserved_end + page).unwrap();
        let mapping = required_boot_mappings(&excluded, start..reserved_end, 0..0).unwrap();
        assert_eq!(mapping, start..reserved_end);
        assert!(matches!(
            required_boot_mappings(&excluded, start..reserved_end + 1, 0..0),
            Err(NoMapError::MappingConflict { .. })
        ));

        // UEFI ACPI_RECLAIM entries are represented as Reserved by memmap.
        let reserved = MemoryDescriptor::new_with_range(
            reserved_end..reserved_end + page,
            MemoryType::Reserved,
        );
        let archive = MemoryDescriptor::new_with_range(
            reserved_end + page..reserved_end + 3 * page,
            MemoryType::BootData,
        );
        let free = MemoryDescriptor::new_with_range(start..reserved_end, MemoryType::Free);
        let kimage = MemoryDescriptor::new_with_range(start..reserved_end, MemoryType::KImage);

        let mut map = MemoryMap::new();
        for descriptor in [free.clone(), reserved.clone(), archive.clone()] {
            insert_memory_descriptor(&mut map, descriptor).unwrap();
        }
        insert_memory_descriptor(&mut map, kimage.clone()).unwrap();

        assert!(map.iter().any(|entry| entry == &kimage));
        assert!(map.iter().any(|entry| entry == &reserved));
        assert!(map.iter().any(|entry| entry == &archive));

        let old_reservation_end = image_end.align_up(2 * MB);
        assert_ne!(old_reservation_end, mapping.end);
        let expanded =
            MemoryDescriptor::new_with_range(start..old_reservation_end, MemoryType::KImage);
        let mut expanded_map = MemoryMap::new();
        for descriptor in [reserved, archive, free] {
            insert_memory_descriptor(&mut expanded_map, descriptor).unwrap();
        }
        assert!(matches!(
            insert_memory_descriptor(&mut expanded_map, expanded),
            Err(RangeError::Conflict { .. })
        ));
    }
}
