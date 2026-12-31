//! Physical memory discovery and boot page-table management.

use core::ops::Range;

use byte_unit::{Byte, UnitType};
pub use kernutil::memory::{
    MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType, PageTableInfo,
};
use ranges_ext::*;

mod layout;
/// Boot-time page-table construction and mapping operations.
pub mod mmu;
pub(crate) use crate::no_map;
pub(crate) mod ram;
pub(crate) mod region;

pub use mmu::PteConfig;
pub use no_map::{NoMapError, NoMapRegions};
pub use page_table_generic::*;

use crate::{ArchTrait, DCacheOp, arch::Arch, boot_cell::BootCell};

/// Number of bytes in one kibibyte.
pub const KB: usize = 1024;
/// Number of bytes in one mebibyte.
pub const MB: usize = 1024 * KB;
/// Number of bytes in one gibibyte.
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

/// Load address of the kernel start
static mut KIMAGE_START: Option<PhysAddr> = None;
/// Load address of the kernel end
static mut KIMAGE_END: PhysAddr = PhysAddr::from_usize(0);

pub use crate::no_map::MemoryMap;
pub(crate) use crate::no_map::{
    BOOT_INPUT_MAP_CAPACITY, MEMORY_MAP_CAPACITY, insert_memory_descriptor,
};

/// Bound for the final inventory, including platform resources and boot allocations.
pub const MAX_PHYS_MEMORY_REGIONS: usize = MEMORY_MAP_CAPACITY;

pub(crate) fn setup_entry(
    kernel_start: PhysAddr,
    kernel_end: PhysAddr,
    kernel_start_link: VirtAddr,
) {
    let start = kernel_start.as_usize();
    assert!(start < kernel_end.as_usize(), "invalid kernel image bounds");
    let end = kimage_reservation_end(kernel_end.as_usize());
    // A high-half link address represents a negative displacement from zero.
    let offset = isize::try_from(start)
        .expect("kernel physical address exceeds the signed address range")
        .checked_sub(kernel_start_link.as_usize() as isize)
        .expect("kernel load offset overflow");

    // SAFETY: the boot CPU sets these immutable values before starting other CPUs.
    unsafe {
        KIMAGE_START = Some(kernel_start);
        KIMAGE_END = end.into();
        VM_LOAD_OFFSET = offset;
    }
}

/// Returns the size in bytes of each boot CPU stack.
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

/// Converts a physical RAM address to the kernel direct-map virtual address.
pub fn __va(paddr: usize) -> *mut u8 {
    crate::arch::Arch::_va(paddr)
}

/// Converts an MMIO physical address to the kernel virtual I/O address.
pub fn __io(paddr: usize) -> *mut u8 {
    crate::arch::Arch::_io(paddr)
}

/// Returns the final virtual address of a per-CPU byte or exclusive stack top.
pub fn cpu_area_phys_to_virt(paddr: usize) -> *mut u8 {
    let Some(layout) = mmu::boot_layout() else {
        return Arch::cpu_area_phys_to_virt(paddr);
    };
    let area = &layout.cpu_area;
    if paddr == area.phys.end {
        return area.virt.end as *mut u8;
    }
    area.phys_to_virt(paddr)
        .expect("address outside the CPU area") as *mut u8
}

/// Computes the final image alias even before the relocation jump.
pub(crate) fn __kimage_va(paddr: usize) -> *mut u8 {
    mmu::boot_layout()
        .expect("image alias requires the installed boot layout")
        .image
        .phys_to_virt(paddr)
        .expect("address outside the kernel image") as *mut u8
}

/// Returns the current physical memory map as a slice of descriptors.
/// Boot-time borrows must end before the next map update or boot takeover.
pub fn memory_map() -> &'static [MemoryDescriptor] {
    MEMORY_MAP.as_slice()
}

/// Applies a data-cache maintenance operation to a mapped virtual range.
pub fn dcache_range(op: DCacheOp, addr: *const u8, size: usize) {
    Arch::dcache_range(op, addr as _, size);
}

fn relocated_layout() -> Option<&'static layout::BootLayout> {
    mmu::boot_layout().filter(|_| mmu::is_kernel_relocated())
}

/// Projects a physical address into the live kernel address space.
///
/// After relocation, the image and per-CPU aliases take precedence over the
/// direct map. The boot layout guarantees that these aliases and all validated
/// RAM fit. Computing an address alone does not establish that it is backed.
///
/// Device mappers also use this function to probe a candidate VA outside RAM.
/// If adding the direct-map offset overflows, the result is a null pointer
/// outside the kernel window so the mapper can allocate a separate VA.
pub fn phys_to_virt(paddr: usize) -> *mut u8 {
    if let Some(layout) = relocated_layout() {
        return layout.phys_to_virt(paddr);
    }
    // Linux unit tests pass process pointers as physical addresses. The kernel's
    // direct mapping windows are inaccessible from userspace.
    if cfg!(target_arch = "loongarch64") && !cfg!(all(test, target_os = "linux", not(axtest))) {
        #[cfg(all(efi, target_arch = "loongarch64"))]
        if crate::arch::efi::preparing_native() {
            return paddr as *mut u8;
        }
        __va(paddr)
    } else {
        paddr as *mut u8
    }
}

/// Translates an image, per-CPU or direct-map address backed by mappable RAM.
///
/// Translation uses the boot layout and final memory map even after a page-table
/// root switch. It never queries the active hardware page tables. A successful
/// translation does not imply any access permissions.
///
/// Returns `None` until the layout is published and the kernel has relocated.
/// Holes, excluded pages and device aliases always return `None`. The pointer
/// is never dereferenced.
pub fn try_virt_to_phys(vaddr: *const u8) -> Option<usize> {
    relocated_layout()?.virt_to_phys(vaddr as usize, memory_map())
}

/// Translates a valid boot address, including identity and MMIO aliases.
/// Before relocation or layout publication, normalizes firmware addresses.
///
/// # Panics
/// Panics on an unknown address after relocation and layout publication.
/// Use [`try_virt_to_phys`] to check whether an address maps RAM.
pub fn virt_to_phys(vaddr: *const u8) -> usize {
    let va = vaddr as usize;
    let Some(layout) = relocated_layout() else {
        return Arch::canonicalize_paddr(va);
    };
    layout
        .boot_address_to_phys(va, memory_map())
        .unwrap_or_else(|| panic!("unknown boot virtual address {va:#x}"))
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
    end.checked_next_multiple_of(KIMAGE_MAP_ALIGN)
        .expect("kernel image reservation overflow")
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

/// Returns the platform page size in bytes.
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

pub(super) fn is_mappable_ram(region: &MemoryDescriptor) -> bool {
    region.memory_type != MemoryType::Mmio
        && matches!(
            region.mapping.cache(),
            Some(MemoryCache::Normal | MemoryCache::Uncached)
        )
}

/// Coalesces temporary RAM aliases after no-map pages have been split out.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
pub(crate) fn visit_boot_ram<'a, E: From<NoMapError>>(
    map: impl IntoIterator<Item = &'a MemoryDescriptor>,
    mut visit: impl FnMut(Range<usize>, MemoryMapping) -> Result<(), E>,
) -> Result<(), E> {
    let mut pending: Option<(Range<usize>, MemoryMapping)> = None;
    for region in map {
        if !is_mappable_ram(region) {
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
    display: Option<crate::handoff::protocol::FirmwareDisplay>,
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
        crate::display::activate(self.display);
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
    let kernel = required_boot_mappings(&excluded, kernel, 0..0)?;
    reserve_kimage(map, &kernel)?;
    check_required_memory(map, &excluded)?;
    excluded.apply(map)?;
    platform.reserve(map, &excluded)?;
    let display = crate::display::prepare(map, &excluded, fdt)?;
    map.sort_unstable_by_key(|entry| entry.physical_start);
    if map.len() > BOOT_INPUT_MAP_CAPACITY {
        return Err(NoMapError::Capacity);
    }
    // SAFETY: the boot CPU is preparing a single candidate. EFI drops a
    // rejected candidate before obtaining and validating another map key.
    let mut mappings = unsafe { mmu::MappingPlan::acquire() }?;
    let allocations = select_free_range(map, &excluded, kernel, &mut mappings)?;
    allocations.validate(map)?;
    let display = display.filter(|d| crate::display::mapped(*d, map, &mappings));
    Ok(PreparedBootMemory {
        display,
        mappings,
        allocations,
        archive,
    })
}

fn reserve_kimage(map: &mut MemoryMap, kernel: &Range<usize>) -> Result<(), NoMapError> {
    let image = MemoryDescriptor::new_with_range(kernel.clone(), MemoryType::KImage);
    // Insertion can bridge holes and overwrite Free entries regardless of mapping policy.
    map.sort_unstable_by_key(|entry| entry.physical_start);
    if !layout::covered_by(BootMapView::new(map), kernel, |entry| {
        ram::is_boot_ram(entry) || entry == &image
    }) {
        return Err(NoMapError::ReservationConflict);
    }
    insert_memory_descriptor(map, image).map_err(reservation_error)
}

/// Returns the architecture's user and kernel virtual-address layout.
pub fn virtual_address_space() -> Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError> {
    Arch::virtual_address_space()
}

/// # Safety
/// Boot CPU only, after installing its own stack, page tables, exception vectors
/// and CPU-local area, before publishing platform RAM lists or starting SMP.
/// No earlier `memory_map()` borrow may remain reachable across this mutation.
pub unsafe fn complete_boot_takeover() {
    #[cfg(efi)]
    // SAFETY: forwarded from the platform's boot CPU takeover contract.
    unsafe {
        crate::handoff::received::complete_takeover()
    };
}

#[cfg(test)]
mod tests {
    use EarlyMmioAuthorization::{ConfirmedDevice, OutsideRam};
    use num_align::NumAlign;

    use super::*;

    #[test]
    fn reserved_ram_mapping_excludes_no_map_and_rejects_required_backing() {
        use alloc::vec::Vec;

        let word =
            |structure: &mut Vec<u8>, value: u32| structure.extend_from_slice(&value.to_be_bytes());
        let mut structure = Vec::new();
        word(&mut structure, 1);
        word(&mut structure, 0);
        word(&mut structure, 1);
        structure.extend_from_slice(b"reserved-memory\0");
        for (offset, value) in [
            (0, &2u32.to_be_bytes()[..]),
            (15, &2u32.to_be_bytes()[..]),
            (27, &[][..]),
        ] {
            word(&mut structure, 3);
            word(&mut structure, value.len() as u32);
            word(&mut structure, offset);
            structure.extend_from_slice(value);
        }
        word(&mut structure, 1);
        structure.extend_from_slice(b"pool\0\0\0\0");
        word(&mut structure, 3);
        word(&mut structure, 16);
        word(&mut structure, 34);
        structure.extend_from_slice(&0x2001u64.to_be_bytes());
        structure.extend_from_slice(&0x1000u64.to_be_bytes());
        for value in [3, 0, 38, 2, 2, 2, 9] {
            word(&mut structure, value);
        }
        let strings = b"#address-cells\0#size-cells\0ranges\0reg\0no-map\0";
        let mut bytes = alloc::vec![0u8; 56];
        let total = 56 + structure.len() + strings.len();
        for (index, value) in [
            0xd00dfeed,
            total as u32,
            56,
            (56 + structure.len()) as u32,
            40,
            17,
            16,
            0,
            strings.len() as u32,
            structure.len() as u32,
        ]
        .into_iter()
        .enumerate()
        {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&structure);
        bytes.extend_from_slice(strings);
        let excluded = NoMapRegions::from_fdt(&bytes).unwrap();
        let mut map = MemoryMap::new();
        let mut runtime =
            MemoryDescriptor::new_with_range(0x1000..0x9000, MemoryType::FirmwareRuntime);
        runtime.mapping = MemoryMapping::Mapped {
            cache: crate::mem::MemoryCache::Uncached,
            writable: false,
            executable: false,
        };
        map.push(runtime.clone()).unwrap();
        for kind in [
            MemoryType::FirmwareRuntime,
            MemoryType::KImage,
            MemoryType::PerCpuData,
            MemoryType::BootData,
            MemoryType::ReclaimableInitramfs,
            MemoryType::BootReclaimable,
        ] {
            let required = [MemoryDescriptor::new_with_range(0x3000..0x5000, kind)];
            assert!(matches!(
                check_required_memory(&required, &excluded),
                Err(NoMapError::MappingConflict { .. })
            ));
        }
        NoMapRegions::default().apply(&mut map).unwrap();
        assert_eq!(map.as_slice(), &[runtime.clone()]);

        // A regular reservation can carry its own policy on either side of
        // the exclusion. The excluded pages themselves skip both mappings.
        runtime.memory_type = MemoryType::Reserved;
        map[0] = runtime.clone();
        excluded.apply(&mut map).unwrap();
        assert_eq!(
            map.as_slice(),
            &[
                runtime.clone_with_range(0x1000..0x2000),
                MemoryDescriptor {
                    mapping: MemoryMapping::NoMap,
                    ..MemoryDescriptor::new_with_range(0x2000..0x4000, MemoryType::Reserved)
                },
                runtime.clone_with_range(0x4000..0x9000),
            ]
        );

        // Later platform ranges can fill gaps in the firmware inventory.
        // The exclusion must survive even where no descriptor covered it.
        map.clear();
        map.push(runtime.clone_with_range(0x1000..0x3000)).unwrap();
        map.push(runtime.clone_with_range(0x5000..0x9000)).unwrap();
        excluded.apply(&mut map).unwrap();
        assert_eq!(
            map.as_slice(),
            &[
                runtime.clone_with_range(0x1000..0x2000),
                MemoryDescriptor {
                    mapping: MemoryMapping::NoMap,
                    ..MemoryDescriptor::new_with_range(0x2000..0x4000, MemoryType::Reserved)
                },
                runtime.clone_with_range(0x5000..0x9000),
            ]
        );
    }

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
        let mapping = required_boot_mappings(&excluded, start..image_end, 0..0).unwrap();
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

        let gap = start + page..start + 2 * page;
        let mut map = MemoryMap::new();
        for descriptor in [
            free.clone_with_range(start..gap.start),
            free.clone_with_range(gap.end..reserved_end),
            reserved.clone(),
            archive.clone(),
        ] {
            insert_memory_descriptor(&mut map, descriptor).unwrap();
        }
        let conflict = Err(NoMapError::ReservationConflict);
        let before = map.clone();
        assert_eq!(reserve_kimage(&mut map, &mapping), conflict, "image hole");
        assert_eq!(map, before);

        let middle = free.clone_with_range(gap.clone());
        let mapped = |cache, writable| MemoryMapping::Mapped {
            cache,
            writable,
            executable: false,
        };
        for policy in [
            MemoryMapping::NoMap,
            mapped(MemoryCache::Device, true),
            mapped(MemoryCache::Uncached, true),
            mapped(MemoryCache::Normal, false),
        ] {
            let mut candidate = map.clone();
            candidate
                .push(MemoryDescriptor {
                    mapping: policy,
                    ..middle.clone()
                })
                .unwrap();
            assert_eq!(
                reserve_kimage(&mut candidate, &mapping),
                conflict,
                "{policy:?}"
            );
        }
        let mut partial = map.clone();
        partial.push(kimage.clone_with_range(gap)).unwrap();
        assert_eq!(reserve_kimage(&mut partial, &mapping), conflict);

        // The final fragment may arrive out of physical address order.
        map.push(middle).unwrap();
        let old_reservation_end = image_end.align_up(2 * MB);
        assert_ne!(old_reservation_end, mapping.end);
        assert_eq!(
            reserve_kimage(&mut map.clone(), &(start..old_reservation_end)),
            conflict
        );
        reserve_kimage(&mut map, &mapping).unwrap();
        assert!(map.iter().any(|entry| entry == &kimage));
        assert!(map.iter().any(|entry| entry == &reserved));
        assert!(map.iter().any(|entry| entry == &archive));
        reserve_kimage(&mut map, &mapping).unwrap();
    }
}
