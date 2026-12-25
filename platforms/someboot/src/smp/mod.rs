//! Symmetric multiprocessing startup and per-CPU metadata management.

use core::{alloc::Layout, mem::size_of};

use crate::{
    ArchTrait, DCacheOp,
    arch::Arch,
    boot_cell::BootCell,
    kernel_page_table_paddr,
    mem::{cpu_area_phys_to_virt, dcache_range, page_size, phys_to_virt},
};

mod cpu_iter;
mod layout;
#[cfg(all(efi, target_arch = "riscv64"))]
pub(crate) use layout::early_cpu_area_layout;

struct ReservedCpuAreas {
    start: usize,
    end: usize,
    count: usize,
}

static RESERVED_CPU_AREAS: BootCell<ReservedCpuAreas> = BootCell::new(ReservedCpuAreas {
    start: 0,
    end: 0,
    count: 0,
});
static CPU_AREA_RUNTIME_COUNT: BootCell<usize> = BootCell::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum PerCpuLayoutError {
    #[cfg(any(all(efi, target_arch = "riscv64"), test))]
    #[error("boot hart {hart_id:#x} is missing from the firmware CPU topology")]
    MissingBootHart { hart_id: usize },
    #[error("firmware did not provide any usable CPU")]
    EmptyCpuSet,
    #[error("per-CPU layout alignment {alignment:#x} is not a nonzero power of two")]
    InvalidAlignment { alignment: usize },
    #[error("per-CPU layout address arithmetic overflowed")]
    AddressOverflow,
    #[error("per-CPU linker template range {start:#x}..{end:#x} is malformed")]
    MalformedTemplateRange { start: usize, end: usize },
    #[error("per-CPU allocation size {size:#x} and alignment {alignment:#x} are invalid")]
    InvalidAllocationLayout { size: usize, alignment: usize },
}

fn __cpu_id_list() -> impl Iterator<Item = usize> {
    cpu_iter::cpu_id_list()
}

fn checked_align_up_pow2(value: usize, alignment: usize) -> Result<usize, PerCpuLayoutError> {
    if !alignment.is_power_of_two() {
        return Err(PerCpuLayoutError::InvalidAlignment { alignment });
    }
    let mask = alignment - 1;
    value
        .checked_add(mask)
        .map(|aligned| aligned & !mask)
        .ok_or(PerCpuLayoutError::AddressOverflow)
}

fn checked_allocation_layout(size: usize, alignment: usize) -> Result<Layout, PerCpuLayoutError> {
    Layout::from_size_align(size, alignment)
        .map_err(|_| PerCpuLayoutError::InvalidAllocationLayout { size, alignment })
}

fn meta_align() -> usize {
    core::mem::align_of::<PerCpuMeta>().max(64)
}

fn cpu_area_region_alignment() -> Result<usize, PerCpuLayoutError> {
    let alignment = page_size()
        .max(meta_align())
        .max(cpu_area_template_alignment()?);
    if !alignment.is_power_of_two() {
        return Err(PerCpuLayoutError::InvalidAlignment { alignment });
    }
    Ok(alignment)
}

fn cpu_area_template_alignment() -> Result<usize, PerCpuLayoutError> {
    unsafe extern "C" {
        static __PERCPU_TEMPLATE_ALIGN_START: u8;
        static __PERCPU_TEMPLATE_ALIGN_END: u8;
    }
    let start = core::ptr::addr_of!(__PERCPU_TEMPLATE_ALIGN_START) as usize;
    let end = core::ptr::addr_of!(__PERCPU_TEMPLATE_ALIGN_END) as usize;
    let alignment = end
        .checked_sub(start)
        .ok_or(PerCpuLayoutError::MalformedTemplateRange { start, end })?;
    if !alignment.is_power_of_two() {
        return Err(PerCpuLayoutError::InvalidAlignment { alignment });
    }
    Ok(alignment)
}

pub(crate) use layout::{BootCpuLayout, boot_cpu_layout, initialize_cpu_areas};

/// Returns the reserved, mapped storage for the platform to construct typed CPU-local data.
pub fn reserved_percpu_layout() -> Option<PerCpuDataLayout> {
    percpu_layout_for_count(allocated_cpu_count())
}

/// Finalizes the boot metadata and makes the typed areas visible to later accessors.
///
/// # Safety
/// Only the boot CPU may call this, once, after constructing the typed CPU-local
/// data in the reserved areas. No secondary CPU or local IRQ handler may access
/// boot metadata until after this function returns.
pub(crate) unsafe fn publish_percpu_layout() {
    let cpu_count = allocated_cpu_count();
    assert_eq!(runtime_cpu_count(), 0, "CPU areas already published");
    initialize_runtime_metadata();
    let allocation = cpu_area_region();
    let allocation_size = allocation
        .end
        .checked_sub(allocation.start)
        .expect("reserved per-CPU range must remain ordered");
    dcache_range(
        DCacheOp::CleanInvalidate,
        cpu_area_phys_to_virt(allocation.start),
        allocation_size,
    );
    // SAFETY: the boot CPU is the sole publisher. Secondary startup publishes
    // the completed area and metadata before any secondary observes the count.
    unsafe { CPU_AREA_RUNTIME_COUNT.update(|count| *count = cpu_count) };
}

/// Publishes the page-table facts consumed by secondary boot trampolines and
/// reports the boot root's retirement.
///
/// Final-high initialization has already constructed and exposed every
/// CPU-local Rust value. This late phase may update only the separate boot
/// metadata records; touching the complete allocation would also invalidate
/// live CPU data and primary/secondary stacks.
///
/// The recorded root and the reported fact come from one architecture
/// decision. A build whose final root is the boot root keeps the boot root and
/// reports `false`, so its ordinary startup is unchanged.
pub(crate) fn finalize_secondary_boot_metadata() -> bool {
    let boot_table = crate::mem::mmu::boot_table_addr();
    let primary_table = kernel_page_table_paddr();
    let transition = Arch::secondary_boot_table_paddr(boot_table, primary_table);
    let secondary_table = transition.unwrap_or(boot_table);
    for meta in cpu_meta_list_mut() {
        meta.boot_table_paddr = secondary_table;
        meta.primary_table_paddr = primary_table;
        dcache_range(
            DCacheOp::Clean,
            core::ptr::from_ref(meta).cast::<u8>(),
            size_of::<PerCpuMeta>(),
        );
    }
    // A single-hart MAE platform has no secondary that could reload the
    // initial root. The primary must already have installed a different root.
    #[cfg(all(target_arch = "riscv64", feature = "thead-mae"))]
    if runtime_cpu_count() == 1 && primary_table != 0 && primary_table != boot_table {
        return true;
    }
    transition.is_some()
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
/// Architecture-neutral per-CPU metadata published for boot and runtime use.
pub struct PerCpuMeta {
    /// Physical address of the top of this CPU's boot stack.
    pub stack_top: usize,
    /// The hardware ID of the CPU, e.g. hart id in RISC-V or MPIDR in ARM
    pub cpu_id: usize,
    /// The logical index of the CPU, assigned by the bootloader or determined by the OS
    pub cpu_idx: usize,

    /// Virtual address corresponding to `stack_top`.
    pub stack_top_virt: usize,
    /// Virtual address of the common secondary-CPU entry point.
    pub entry_virt: usize,

    /// Physical address of the boot page-table root used by secondary CPUs.
    pub boot_table_paddr: usize,
    /// Physical address of the primary kernel page-table root.
    pub primary_table_paddr: usize,
    /// Immutable boot capacity in the Linux 0..=1024 scale.
    pub capacity: u16,
}

/// Immutable CPU identity resolved from the allocated per-CPU metadata table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeCpuTarget {
    logical_index: usize,
    hardware_id: usize,
}

impl RuntimeCpuTarget {
    /// Returns the dense logical CPU index used by kernel data structures.
    pub const fn logical_index(self) -> usize {
        self.logical_index
    }

    /// Returns the firmware/hardware CPU identity used by architecture IPIs.
    pub const fn hardware_id(self) -> usize {
        self.hardware_id
    }
}

/// Failure to resolve one runtime CPU target without firmware parsing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RuntimeCpuTargetError {
    /// The logical CPU has no allocated metadata slot.
    #[error("logical CPU index has no allocated metadata slot")]
    Missing,
    /// The requested slot contains metadata for a different logical CPU.
    #[error("per-CPU metadata logical index mismatch")]
    IndexMismatch,
}

#[allow(dead_code)]
pub(crate) fn cpu_area_virtual_region() -> core::ops::Range<usize> {
    let start = cpu_area_phys_to_virt(RESERVED_CPU_AREAS.start);
    let end = cpu_area_phys_to_virt(RESERVED_CPU_AREAS.end);
    start as usize..end as usize
}

/// Iterates over all published per-CPU metadata records in logical CPU order.
pub fn cpu_meta_list() -> impl Iterator<Item = PerCpuMeta> {
    CpuMetaIter { next: 0 }
}

/// Returns the published metadata for logical CPU `idx`, if allocated.
pub fn cpu_meta(idx: usize) -> Option<PerCpuMeta> {
    if idx >= runtime_cpu_count() {
        return None;
    }
    cpu_meta_slot(idx)
}

fn cpu_meta_slot(idx: usize) -> Option<PerCpuMeta> {
    let meta_start = cpu_meta_addr(idx)?;
    let meta_va = phys_to_virt(meta_start);
    debug_assert_eq!((meta_va as usize) % meta_align(), 0);
    // SAFETY: the caller checked the published count. The boot CPU constructs
    // every aligned slot before publishing the area. Later CPU startup makes
    // those writes visible before a secondary accesses the metadata.
    Some(unsafe { *(meta_va as *const PerCpuMeta) })
}

/// Resolves one logical CPU through shutdown-lifetime per-CPU metadata.
///
/// This path performs one bounds check and one metadata load. It never falls
/// back to ACPI/FDT discovery and is therefore safe to use from bounded IPI
/// send paths after [`alloc_percpu`] completes.
pub fn runtime_cpu_target(idx: usize) -> Result<RuntimeCpuTarget, RuntimeCpuTargetError> {
    if idx >= runtime_cpu_count() {
        return Err(RuntimeCpuTargetError::Missing);
    }
    let meta = cpu_meta(idx).ok_or(RuntimeCpuTargetError::Missing)?;
    if meta.cpu_idx != idx {
        return Err(RuntimeCpuTargetError::IndexMismatch);
    }
    Ok(RuntimeCpuTarget {
        logical_index: idx,
        hardware_id: meta.cpu_id,
    })
}

/// Returns the immutable boot capacity for one logical CPU, in `0..=1024`.
///
/// Missing or incomplete firmware capacity data gives 1024 for every CPU.
/// Returns `None` before metadata publication or for an invalid logical index.
/// Reads only published metadata; no firmware parsing or allocation occurs.
pub fn cpu_capacity(cpu_index: usize) -> Option<u16> {
    cpu_meta(cpu_index).map(|meta| meta.capacity)
}

/// Returns the number of CPU slots published by [`alloc_percpu`].
///
/// Unlike [`cpu_count`], this accessor never revisits firmware tables.
pub fn runtime_cpu_count() -> usize {
    *CPU_AREA_RUNTIME_COUNT
}

/// Physical address of cpu meta
pub(crate) fn cpu_meta_addr(idx: usize) -> Option<usize> {
    layout::cpu_meta_addr(idx)
}

pub(crate) fn cpu_area_phys(idx: usize) -> Option<usize> {
    layout::cpu_area_phys(idx)
}

/// Returns a virtual pointer to the reserved CPU-local data area for `idx`.
///
/// Returns `None` before CPU areas are allocated or when `idx` is out of
/// range.
pub fn percpu_data_ptr(idx: usize) -> Option<*mut u8> {
    cpu_area_phys(idx).map(cpu_area_phys_to_virt)
}

/// Contiguous runtime layout of the platform-owned CPU-local data areas.
///
/// The runtime layout is published after all typed values and prefixes have
/// been constructed in the reserved areas.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct PerCpuDataLayout {
    /// Virtual address of logical CPU zero's data area.
    pub runtime_base: usize,
    /// Byte distance between adjacent logical CPU data areas.
    pub area_stride: usize,
    /// Number of allocated logical CPU data areas.
    pub area_count: u32,
}

/// Returns the platform-owned contiguous CPU-local data layout.
pub fn percpu_data_layout() -> Option<PerCpuDataLayout> {
    percpu_layout_for_count(runtime_cpu_count())
}

fn percpu_layout_for_count(count: usize) -> Option<PerCpuDataLayout> {
    let area_count = u32::try_from(count).ok()?;
    if area_count == 0 {
        return None;
    }
    let runtime_base = percpu_data_ptr(0)? as usize;
    let area_stride = layout::cpu_area_stride();
    let last_offset = area_stride.checked_mul(area_count as usize - 1)?;
    runtime_base.checked_add(last_offset)?;
    Some(PerCpuDataLayout {
        runtime_base,
        area_stride,
        area_count,
    })
}

/// Returns the final mapped stack top without reading unpublished metadata.
///
/// Primary MMU transitions use this pure reserved-layout calculation before
/// [`publish_percpu_layout`] constructs and publishes [`PerCpuMeta`].
pub(crate) fn primary_stack_top_virtual() -> Option<usize> {
    // Firmware CPU enumeration always places the boot CPU first.
    layout::cpu_stack_top(0).map(|stack_top| cpu_area_phys_to_virt(stack_top) as usize)
}

/// Returns the current hardware CPU ID from the early boot register convention.
///
/// On RISC-V, `sscratch` points to the versioned boot record that owns the hart
/// ID. Before online publication, the platform binder selects LinuxCurrent
/// (`tp` is the boot/current header and `sscratch=0`) or UnikernelTls
/// (`sscratch` is the CPU-area prefix and `tp` is TLS).
pub fn early_current_hart_id() -> usize {
    Arch::cpu_current_hartid()
}

/// Returns the logical index of the calling CPU from the early boot register
/// convention.
///
/// Panics if the current hardware ID is absent from the discovered CPU list.
pub fn early_current_cpu_idx() -> usize {
    let hart_id = early_current_hart_id();
    cpu_id_to_idx(hart_id)
        .unwrap_or_else(|| panic!("Current CPU hart id {hart_id:#x} not found in CPU list"))
}

/// Returns the logical index of the calling CPU, or `None` if its hardware ID
/// is not present in the discovered CPU list.
pub fn try_early_cpu_idx() -> Option<usize> {
    cpu_id_to_idx(early_current_hart_id())
}

fn cpu_id_to_idx_from_sources<I>(
    hardware_id: usize,
    runtime_count: usize,
    mut meta_at: impl FnMut(usize) -> Option<PerCpuMeta>,
    early_ids: impl FnOnce() -> I,
) -> Option<usize>
where
    I: Iterator<Item = usize>,
{
    if runtime_count == 0 {
        return early_ids().position(|id| id == hardware_id);
    }

    let mut matching_index = None;
    for cpu_index in 0..runtime_count {
        let meta = meta_at(cpu_index)?;
        if meta.cpu_idx != cpu_index {
            return None;
        }
        if meta.cpu_id == hardware_id {
            matching_index = Some(cpu_index);
        }
    }
    matching_index
}

fn cpu_idx_to_id_from_sources<I>(
    cpu_index: usize,
    runtime_count: usize,
    meta_at: impl FnOnce(usize) -> Option<PerCpuMeta>,
    early_ids: impl FnOnce() -> I,
) -> Option<usize>
where
    I: Iterator<Item = usize>,
{
    if runtime_count == 0 {
        return early_ids().nth(cpu_index);
    }
    if cpu_index >= runtime_count {
        return None;
    }

    let meta = meta_at(cpu_index)?;
    (meta.cpu_idx == cpu_index).then_some(meta.cpu_id)
}

fn cpu_count_from_sources<I>(runtime_count: usize, early_ids: impl FnOnce() -> I) -> usize
where
    I: Iterator<Item = usize>,
{
    if runtime_count == 0 {
        early_ids().count()
    } else {
        runtime_count
    }
}

/// Maps a firmware hardware CPU ID to its dense logical CPU index.
///
/// Uses published per-CPU metadata after CPU startup is finalized and falls
/// back to firmware CPU enumeration before publication. Returns `None` when
/// the hardware ID is unknown or published metadata is inconsistent.
pub fn cpu_id_to_idx(hardware_id: usize) -> Option<usize> {
    let runtime_count = runtime_cpu_count();
    cpu_id_to_idx_from_sources(hardware_id, runtime_count, cpu_meta_slot, __cpu_id_list)
}

/// Maps a dense logical CPU index to its firmware hardware CPU ID.
///
/// Uses published per-CPU metadata when available and firmware enumeration
/// before publication. Returns `None` for an out-of-range index or
/// inconsistent metadata.
pub fn cpu_idx_to_id(cpu_index: usize) -> Option<usize> {
    let runtime_count = runtime_cpu_count();
    cpu_idx_to_id_from_sources(cpu_index, runtime_count, cpu_meta_slot, __cpu_id_list)
}

/// Returns the number of CPUs discovered by the boot runtime.
///
/// Returns the published runtime slot count once available; otherwise it
/// counts the firmware-enumerated CPU list.
pub fn cpu_count() -> usize {
    let runtime_count = runtime_cpu_count();
    cpu_count_from_sources(runtime_count, __cpu_id_list)
}

struct CpuMetaIter {
    next: usize,
}

impl Iterator for CpuMetaIter {
    type Item = PerCpuMeta;

    fn next(&mut self) -> Option<Self::Item> {
        let meta = cpu_meta(self.next)?;
        self.next += 1;
        Some(meta)
    }
}

fn cpu_meta_list_mut() -> impl Iterator<Item = &'static mut PerCpuMeta> {
    CpuMetaIterMutable { next: 0 }
}

struct CpuMetaIterMutable {
    next: usize,
}

impl Iterator for CpuMetaIterMutable {
    type Item = &'static mut PerCpuMeta;

    fn next(&mut self) -> Option<Self::Item> {
        let meta_start = cpu_meta_addr(self.next)?;
        let meta_va = phys_to_virt(meta_start);
        debug_assert_eq!((meta_va as usize) % meta_align(), 0);
        let meta = unsafe { &mut *(meta_va as *mut PerCpuMeta) };
        self.next += 1;
        Some(meta)
    }
}

fn cpu_area_template_range() -> core::ops::Range<usize> {
    unsafe extern "C" {
        static __CPU_LOCAL_AREA_PREFIX: u8;
        static __CPU_LOCAL_TEMPLATE_END: u8;
    }
    let start = core::ptr::addr_of!(__CPU_LOCAL_AREA_PREFIX) as usize;
    let end = core::ptr::addr_of!(__CPU_LOCAL_TEMPLATE_END) as usize + 1;
    start..end
}

fn cpu_area_template_size() -> Result<usize, PerCpuLayoutError> {
    let range = cpu_area_template_range();
    range
        .end
        .checked_sub(range.start)
        .ok_or(PerCpuLayoutError::MalformedTemplateRange {
            start: range.start,
            end: range.end,
        })
}

fn set_cpu_area_region(start: usize, size: usize, cpu_count: usize) {
    let end = start
        .checked_add(size)
        .expect("the allocator returned a wrapping per-CPU region");
    // SAFETY: the boot CPU reserves the layout once, before publishing any CPU areas.
    unsafe {
        RESERVED_CPU_AREAS.update(|areas| {
            debug_assert_eq!(areas.count, 0);
            *areas = ReservedCpuAreas {
                start,
                end,
                count: cpu_count,
            };
        });
    }
}

fn initialize_runtime_metadata() {
    let entry_phys = crate::mem::virt_to_phys(Arch::secondary_kernel_entry_fn_address().cast());
    let entry_virt = crate::mem::__kimage_va(entry_phys) as usize;
    let cpu_ids = cpu_iter::cpu_id_list();
    let capacities = cpu_ids
        .capacity_fdt(crate::fdt::fdt_base)
        .and_then(|fdt| crate::fdt::CpuCapacities::from_fdt(fdt, cpu_ids.clone()));
    for (cpu_index, hardware_id) in cpu_ids.enumerate() {
        let meta_start = cpu_meta_addr(cpu_index)
            .expect("reserved per-CPU metadata slot must remain addressable");
        let stack_top = layout::cpu_stack_top(cpu_index)
            .expect("reserved per-CPU stack slot must remain addressable");
        let meta = PerCpuMeta {
            stack_top,
            cpu_id: hardware_id,
            cpu_idx: cpu_index,
            stack_top_virt: cpu_area_phys_to_virt(stack_top) as usize,
            entry_virt,
            boot_table_paddr: 0,
            primary_table_paddr: 0,
            capacity: capacities
                .as_ref()
                .and_then(|caps| caps.get(hardware_id))
                .unwrap_or(crate::fdt::CPU_CAPACITY_SCALE),
        };
        let meta_va = phys_to_virt(meta_start);
        debug_assert_eq!((meta_va as usize) % meta_align(), 0);
        // SAFETY: the boot CPU exclusively owns this reserved aligned slot.
        unsafe { meta_va.cast::<PerCpuMeta>().write(meta) };
    }
}

pub(crate) fn allocated_cpu_count() -> usize {
    RESERVED_CPU_AREAS.count
}

/// Physical region that owns every runtime CPU area, metadata record, and stack.
pub(crate) fn cpu_area_region() -> core::ops::Range<usize> {
    RESERVED_CPU_AREAS.start..RESERVED_CPU_AREAS.end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_metadata<const N: usize>(hardware_ids: [usize; N]) -> [PerCpuMeta; N] {
        core::array::from_fn(|cpu_index| PerCpuMeta {
            stack_top: 0,
            cpu_id: hardware_ids[cpu_index],
            cpu_idx: cpu_index,
            stack_top_virt: 0,
            entry_virt: 0,
            boot_table_paddr: 0,
            primary_table_paddr: 0,
            capacity: crate::fdt::CPU_CAPACITY_SCALE,
        })
    }

    #[test]
    fn extreme_alignment_input_does_not_wrap_or_panic() {
        assert_eq!(
            checked_align_up_pow2(usize::MAX, 4096),
            Err(PerCpuLayoutError::AddressOverflow)
        );
    }

    #[test]
    fn unpublished_cpu_count_uses_early_ids() {
        assert_eq!(cpu_count_from_sources(0, || [2, 0, 1, 3].into_iter()), 4);
    }

    #[test]
    fn published_cpu_count_does_not_query_early_ids() {
        assert_eq!(
            cpu_count_from_sources(4, || -> core::array::IntoIter<usize, 0> {
                panic!("early CPU IDs queried after publication")
            }),
            4
        );
    }

    #[test]
    fn unpublished_hardware_id_lookup_uses_early_ids() {
        assert_eq!(
            cpu_id_to_idx_from_sources(
                1,
                0,
                |_| panic!("runtime metadata queried before publication"),
                || [2, 0, 1, 3].into_iter(),
            ),
            Some(2)
        );
    }

    #[test]
    fn published_hardware_id_lookup_does_not_query_early_ids() {
        let metadata = runtime_metadata([2, 0, 1, 3]);

        assert_eq!(
            cpu_id_to_idx_from_sources(
                1,
                metadata.len(),
                |slot| metadata.get(slot).copied(),
                || -> core::array::IntoIter<usize, 0> {
                    panic!("early CPU IDs queried after publication")
                },
            ),
            Some(2)
        );
    }

    #[test]
    fn published_hardware_id_lookup_rejects_missing_or_inconsistent_metadata() {
        let metadata = runtime_metadata([2, 0, 1, 3]);
        assert_eq!(
            cpu_id_to_idx_from_sources(
                7,
                metadata.len(),
                |slot| metadata.get(slot).copied(),
                || -> core::array::IntoIter<usize, 0> {
                    panic!("early CPU IDs queried after publication")
                },
            ),
            None
        );

        let mut inconsistent = metadata;
        inconsistent[1].cpu_idx = 2;
        assert_eq!(
            cpu_id_to_idx_from_sources(
                3,
                inconsistent.len(),
                |slot| inconsistent.get(slot).copied(),
                || -> core::array::IntoIter<usize, 0> {
                    panic!("early CPU IDs queried after publication")
                },
            ),
            None
        );
    }

    #[test]
    fn published_hardware_id_lookup_validates_slots_after_the_match() {
        let mut metadata = runtime_metadata([2, 0, 1, 3]);
        metadata[3].cpu_idx = 2;

        assert_eq!(
            cpu_id_to_idx_from_sources(
                2,
                metadata.len(),
                |slot| metadata.get(slot).copied(),
                || -> core::array::IntoIter<usize, 0> {
                    panic!("early CPU IDs queried after publication")
                },
            ),
            None
        );
    }

    #[test]
    fn unpublished_logical_index_lookup_uses_early_ids() {
        assert_eq!(
            cpu_idx_to_id_from_sources(
                2,
                0,
                |_| panic!("runtime metadata queried before publication"),
                || [2, 0, 1, 3].into_iter(),
            ),
            Some(1)
        );
    }

    #[test]
    fn published_logical_index_lookup_does_not_query_early_ids() {
        let metadata = runtime_metadata([2, 0, 1, 3]);

        assert_eq!(
            cpu_idx_to_id_from_sources(
                2,
                metadata.len(),
                |slot| metadata.get(slot).copied(),
                || -> core::array::IntoIter<usize, 0> {
                    panic!("early CPU IDs queried after publication")
                },
            ),
            Some(1)
        );
    }

    #[test]
    fn published_logical_index_lookup_rejects_inconsistent_metadata() {
        let mut metadata = runtime_metadata([2, 0, 1, 3]);
        metadata[2].cpu_idx = 1;

        assert_eq!(
            cpu_idx_to_id_from_sources(
                2,
                metadata.len(),
                |slot| metadata.get(slot).copied(),
                || -> core::array::IntoIter<usize, 0> {
                    panic!("early CPU IDs queried after publication")
                },
            ),
            None
        );
    }
}
