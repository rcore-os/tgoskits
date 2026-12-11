use core::ops::Range;

use byte_unit::{Byte, UnitType};
pub use kernutil::memory::{MemoryDescriptor, MemoryType, PageTableInfo};
use num_align::NumAlign;
use ranges_ext::*;

pub mod mmu;
pub(crate) mod ram;
pub(crate) mod region;

pub use mmu::{MemAttributes, PteConfig};
pub use page_table_generic::*;

use crate::{ArchTrait, DCacheOp, arch::Arch, boot_cell::BootCell, smp::cpu_area_region};

pub const KB: usize = 1024;
pub const MB: usize = 1024 * KB;
pub const GB: usize = 1024 * MB;
/// Alignment of the boot page-table mapping, not physical KImage ownership.
pub const KIMAGE_MAP_ALIGN: usize = 2 * MB;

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

const MEMORY_MAP_CAPACITY: usize = 512;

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

/// kernel image 物理地址转换为内核虚拟地址
pub(crate) fn __kimage_va(paddr: usize) -> *mut u8 {
    (paddr as isize - vm_load_offset()) as usize as *mut u8
}

pub(crate) fn __kimage_va_to_pa(vaddr: *const u8) -> usize {
    (vaddr as usize as isize + vm_load_offset()) as usize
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
        if kimage_range().contains(&paddr) {
            __kimage_va(paddr)
        } else if cpu_area_region().contains(&paddr) {
            cpu_area_phys_to_virt(paddr)
        } else {
            __va(paddr)
        }
    } else if cfg!(target_arch = "loongarch64") {
        __va(paddr)
    } else {
        paddr as *mut u8
    }
}

pub fn virt_to_phys(vaddr: *const u8) -> usize {
    crate::arch::Arch::virt_to_phys(vaddr)
}

pub(crate) fn _fixmap_io(paddr: usize) -> *mut u8 {
    if mmu::is_kernel_relocated() || cfg!(target_arch = "loongarch64") {
        __io(paddr)
    } else {
        paddr as *mut u8
    }
}

pub(crate) fn establish_boot_memory_map() {
    #[cfg(efi)]
    crate::efi_stub::init_boot_memory_map();
    #[cfg(not(efi))]
    crate::fdt::init_memory_map();

    let kernel_range = kimage_range();
    let result = add_memory_descriptor(MemoryDescriptor {
        physical_start: kernel_range.start,
        size_in_bytes: kernel_range.end - kernel_range.start,
        memory_type: MemoryType::KImage,
    });
    if let Err(error) = result {
        #[cfg(target_arch = "loongarch64")]
        println!(
            "KImage reservation failed: range={kernel_range:#x?}, entries={}, error={error:?}",
            memory_map().len(),
        );
        panic!("failed to add KImage memory descriptor {kernel_range:#x?}: {error:?}");
    }
    reserve_arch_early_ranges();

    // Early page-table carving and the platform RAM lists read this map as an
    // ordered, disjoint source, so publish it in physical order.
    // SAFETY: boot CPU only, before any concurrent reader observes the map.
    unsafe { MEMORY_MAP.update(|map| map.sort_unstable_by_key(|desc| desc.physical_start)) };
}

/// Gives the boot CPU exclusive access to amend the physical resource map.
///
/// # Safety
/// Call on the boot CPU before starting the boot allocator. The callback must
/// not access the map through any other path, including via diagnostics.
pub(crate) unsafe fn update_boot_memory_map<R>(f: impl FnOnce(&mut MemoryMap) -> R) -> R {
    // SAFETY: the caller guarantees exclusive access throughout the callback.
    unsafe { MEMORY_MAP.update(f) }
}

pub(crate) fn start_boot_allocation() {
    print_memory_map();

    let mut free_range = None;

    for desc in memory_map().iter() {
        if desc.memory_type == MemoryType::Free && desc.size_in_bytes > 8 * MB {
            free_range = Some(desc.physical_start..(desc.physical_start + desc.size_in_bytes));
            break;
        }
    }

    ram::init(free_range.expect("No free memory"));

    crate::fdt::save_fdt();
    crate::smp::alloc_percpu();
}

fn reserve_arch_early_ranges() {
    #[cfg(target_arch = "x86_64")]
    {
        // AP trampoline lives in low memory and must stay reserved.
        let tramp = crate::arch::power::AP_TRAMPOLINE_PADDR;
        let desc =
            MemoryDescriptor::new_aligned(tramp, page_size(), MemoryType::Reserved, page_size());
        match add_memory_descriptor(desc) {
            Ok(()) => {}
            Err(RangeError::Conflict { existing, .. })
                if existing.memory_type == MemoryType::ReservedNoMap =>
            {
                // The trampoline has to be mapped for secondary CPU startup, so
                // a firmware `no-map` claim over it cannot be honored.
                panic!("x86 AP trampoline {tramp:#x} lies in a firmware no-map region");
            }
            Err(RangeError::Conflict { existing, .. })
                if existing.memory_type != MemoryType::Free =>
            {
                // Already reserved by firmware map; keep it as-is.
            }
            Err(err) => panic!("failed to reserve x86 AP trampoline: {err:?}"),
        }
    }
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
pub(crate) fn kimage_mapping_range() -> core::ops::Range<usize> {
    #[cfg(target_arch = "riscv64")]
    return kimage_range();

    #[cfg(not(target_arch = "riscv64"))]
    kimage_mapping_cover(&kimage_range())
}

#[cfg(any(not(target_arch = "riscv64"), test))]
fn kimage_mapping_cover(range: &core::ops::Range<usize>) -> core::ops::Range<usize> {
    let size = range
        .len()
        .checked_next_multiple_of(KIMAGE_MAP_ALIGN)
        .expect("kernel image mapping range overflows");
    range.start
        ..range
            .start
            .checked_add(size)
            .expect("kernel image mapping address overflows")
}

fn kimage_reservation_end(end: usize) -> usize {
    end.align_up(crate::consts::PAGE_SIZE)
}

pub fn page_size() -> usize {
    unsafe extern "C" {
        static PAGE_SIZE: usize;
    }
    core::ptr::addr_of!(PAGE_SIZE) as usize
}

pub(crate) fn memory_map_setup() {
    // let kernel_range = kimage_range();
    // let desc = MemoryDescriptor::new_with_range(kernel_range, MemoryType::KImage);

    // add_memory_descriptor(desc).unwrap();

    let ram_range = ram::used_range();
    if !ram_range.is_empty() {
        let desc = MemoryDescriptor::new_with_range(ram_range, MemoryType::BootData);
        add_memory_descriptor(desc).unwrap();
    }
}

pub(crate) fn print_memory_map() {
    println!("Memory Map:");
    // This is also called before heap initialization from start_boot_allocation().
    unsafe { MEMORY_MAP.update(|m| m.sort_unstable_by_key(|m| m.physical_start)) };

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

fn insert_memory_descriptor(
    map: &mut MemoryMap,
    desc: MemoryDescriptor,
) -> Result<(), RangeError<MemoryDescriptor>> {
    map.merge_add(desc)
}

/// A checked physical mapping change. Dropping it preserves existing ownership.
pub(crate) struct BootMmioReservation<'a> {
    map: &'a mut MemoryMap,
    desc: MemoryDescriptor,
    fragments: heapless::Vec<MemoryDescriptor, 2>,
}

impl BootMmioReservation<'_> {
    pub(crate) fn commit(self) {
        let pages = self.desc.range();
        self.map.retain(|entry| !overlaps(&entry.range(), &pages));
        self.map.extend(self.fragments);
        self.map
            .push(self.desc)
            .expect("prechecked boot MMIO capacity");
        self.map.merge_same_kind();
    }
}

pub(crate) fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Fragments of one range outside a cut stream that is already ordered and
/// disjoint, so a single cursor pass can emit the front and back pieces.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
struct Carved<C> {
    cuts: C,
    cursor: usize,
    end: usize,
    done: bool,
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
impl<C: Iterator<Item = Range<usize>>> Iterator for Carved<C> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Range<usize>> {
        while !self.done {
            let Some(cut) = self.cuts.next() else {
                self.done = true;
                let tail = self.cursor..self.end;
                return (!tail.is_empty()).then_some(tail);
            };
            if cut.end <= self.cursor || cut.start >= self.end {
                continue;
            }
            let fragment = self.cursor..cut.start.min(self.end);
            self.cursor = cut.end.min(self.end);
            if !fragment.is_empty() {
                return Some(fragment);
            }
        }
        None
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
fn carved<C: Iterator<Item = Range<usize>>>(range: Range<usize>, cuts: C) -> Carved<C> {
    Carved {
        cuts,
        cursor: range.start,
        end: range.end,
        done: range.is_empty(),
    }
}

/// Firmware `no-map` ranges from the normalized boot map, in physical order.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn firmware_no_map_ranges() -> impl Iterator<Item = Range<usize>> + Clone {
    memory_map()
        .iter()
        .filter(|desc| desc.memory_type == MemoryType::ReservedNoMap)
        .map(RangeOp::range)
}

/// Early RAM ranges without the device window and firmware `no-map` memory.
///
/// A `no-map` region can sit inside a device-tree memory node, so mapping the
/// node alone would reach memory firmware excluded from every mapping. Both cut
/// streams come from the normalized boot map: nothing is re-parsed from the
/// device tree, the cuts stay ordered and disjoint, and no temporary descriptor
/// array is built on the boot stack.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) fn ram_without_mmio(
    ram: impl Iterator<Item = Range<usize>>,
    mmio: Option<&MemoryDescriptor>,
) -> impl Iterator<Item = Range<usize>> {
    ram_without_unmapped(
        ram,
        mmio.map_or(0..0, RangeOp::range),
        firmware_no_map_ranges(),
    )
}

/// Carves the device window and firmware `no-map` ranges out of every RAM range.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
fn ram_without_unmapped<I, J>(
    ram: I,
    device: Range<usize>,
    no_map: J,
) -> impl Iterator<Item = Range<usize>>
where
    I: Iterator<Item = Range<usize>>,
    J: Iterator<Item = Range<usize>> + Clone,
{
    ram.flat_map(move |range| {
        let cuts = no_map.clone();
        carved(range, core::iter::once(device.clone()))
            .flat_map(move |range| carved(range, cuts.clone()))
    })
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
) -> Result<Option<BootMmioReservation<'_>>, RangeError<MemoryDescriptor>> {
    let pages = desc.range();
    if covers_range(map, &pages, MemoryType::Mmio) {
        return Ok(None);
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
    Ok(Some(BootMmioReservation {
        map,
        desc,
        fragments,
    }))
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

#[cfg(all(efi, target_arch = "loongarch64"))]
pub(crate) fn replace_boot_map(map: MemoryMap) {
    // SAFETY: the receiver calls once before any platform memory cache is built.
    // Early bootstrap readers no longer retain a borrowed map.
    unsafe { MEMORY_MAP.update(|current| *current = map) };
}

#[cfg(test)]
mod tests {
    use EarlyMmioAuthorization::{ConfirmedDevice, OutsideRam};

    use super::*;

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

        assert!(
            prepare_boot_mmio(&mut map, uart, OutsideRam)
                .expect("existing ownership needs no new descriptors")
                .is_none()
        );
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

        prepare_boot_mmio(&mut map, mmio.clone(), ConfirmedDevice)
            .unwrap()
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
    fn kimage_reservation_keeps_mapping_padding_owned_by_other_regions() {
        let page = crate::consts::PAGE_SIZE;
        let start = 0xf85d_e000;
        let image_end = start + 0x4b2_345;
        let reserved_end = kimage_reservation_end(image_end);
        let mapping = kimage_mapping_cover(&(start..reserved_end));
        assert!(mapping.end > reserved_end);
        assert_eq!(mapping.len(), 0x60_0000);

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

        let old_reservation_end = image_end.align_up(KIMAGE_MAP_ALIGN);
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

    #[test]
    fn firmware_no_map_narrows_free_and_reserved_ranges() {
        let no_map = MemoryDescriptor::new_with_range(0x3000..0x4000, MemoryType::ReservedNoMap);
        let mut map = MemoryMap::new();
        insert_memory_descriptor(
            &mut map,
            MemoryDescriptor::new_with_range(0x1000..0x9000, MemoryType::Free),
        )
        .unwrap();
        insert_memory_descriptor(&mut map, no_map.clone()).unwrap();
        map.sort_unstable_by_key(|entry| entry.physical_start);

        assert_eq!(
            map.as_slice(),
            &[
                MemoryDescriptor::new_with_range(0x1000..0x3000, MemoryType::Free),
                no_map.clone(),
                MemoryDescriptor::new_with_range(0x4000..0x9000, MemoryType::Free),
            ]
        );
        // The boot arena only consumes `Free` descriptors, so no allocatable
        // range may still cover the firmware claim.
        assert!(
            map.iter()
                .filter(|entry| entry.memory_type == MemoryType::Free)
                .all(|entry| !overlaps(&entry.range(), &no_map.range()))
        );

        // An ordinary firmware reservation of the same range is narrowed too.
        let mut reserved = MemoryMap::new();
        insert_memory_descriptor(
            &mut reserved,
            MemoryDescriptor::new_with_range(0x3000..0x4000, MemoryType::Reserved),
        )
        .unwrap();
        insert_memory_descriptor(&mut reserved, no_map.clone()).unwrap();
        assert_eq!(reserved.as_slice(), &[no_map.clone()]);

        // Adjacent declarations of the same kind stay one descriptor.
        insert_memory_descriptor(
            &mut map,
            MemoryDescriptor::new_with_range(0x4000..0x5000, MemoryType::ReservedNoMap),
        )
        .unwrap();
        assert!(map.iter().any(|entry| entry
            == &MemoryDescriptor::new_with_range(0x3000..0x5000, MemoryType::ReservedNoMap)));
    }

    #[test]
    fn firmware_no_map_is_never_widened_or_overwritten() {
        let no_map = MemoryDescriptor::new_with_range(0x3000..0x4000, MemoryType::ReservedNoMap);

        for kind in [
            MemoryType::Reserved,
            MemoryType::KImage,
            MemoryType::BootData,
            MemoryType::PerCpuData,
            MemoryType::Mmio,
        ] {
            let mut map = MemoryMap::new();
            insert_memory_descriptor(&mut map, no_map.clone()).unwrap();
            let before = map.clone();
            assert!(matches!(
                insert_memory_descriptor(
                    &mut map,
                    MemoryDescriptor::new_with_range(0x2000..0x5000, kind)
                ),
                Err(RangeError::Conflict { .. })
            ));
            assert_eq!(map.as_slice(), before.as_slice());
        }

        // Boot-stage ownership keeps its own conflicts: a firmware claim cannot
        // overwrite memory the boot stage already owns.
        for kind in [
            MemoryType::KImage,
            MemoryType::BootData,
            MemoryType::PerCpuData,
            MemoryType::Mmio,
        ] {
            let mut claim = MemoryMap::new();
            let protected = MemoryDescriptor::new_with_range(0x3000..0x4000, kind);
            insert_memory_descriptor(&mut claim, protected.clone()).unwrap();
            assert!(matches!(
                insert_memory_descriptor(&mut claim, no_map.clone()),
                Err(RangeError::Conflict { .. })
            ));
            assert_eq!(claim.as_slice(), &[protected]);
        }
    }

    #[test]
    fn early_mapping_stops_at_the_device_window_and_firmware_no_map() {
        let device = MemoryDescriptor::new_with_range(0x2000..0x2100, MemoryType::Mmio);
        let no_map = [0x3000..0x4000, 0x6000..0x7000];
        let mut fragments = heapless::Vec::<Range<usize>, 8>::new();
        for range in ram_without_unmapped(
            core::iter::once(0x1000..0x9000),
            device.range(),
            no_map.clone().into_iter(),
        ) {
            fragments.push(range).unwrap();
        }

        assert_eq!(
            fragments.as_slice(),
            &[
                0x1000..0x2000,
                0x2100..0x3000,
                0x4000..0x6000,
                0x7000..0x9000
            ]
        );
    }
}
