//! Runtime allocation geometry for CPU areas, metadata, and boot stacks.

use core::{alloc::Layout, mem::size_of};

use super::{
    PerCpuLayoutError, PerCpuMeta, allocated_cpu_count, checked_align_up_pow2,
    checked_allocation_layout, cpu_area_region, cpu_area_region_alignment, cpu_area_template_size,
    cpu_iter, meta_align, set_cpu_area_region,
};
use crate::mem::stack_size;

#[derive(Clone, Copy, Debug)]
struct LayoutRequirements {
    data_size: usize,
    metadata_size: usize,
    metadata_alignment: usize,
    stack_size: usize,
    page_alignment: usize,
    region_alignment: usize,
}

#[derive(Clone, Copy, Debug)]
struct LayoutInfo {
    meta_offset: usize,
    stack_offset: usize,
    area_stride: usize,
    allocation_layout: Layout,
}

fn layout_info(cpu_count: usize) -> Result<LayoutInfo, PerCpuLayoutError> {
    calculate_layout(
        cpu_count,
        LayoutRequirements {
            data_size: cpu_area_template_size()?,
            metadata_size: size_of::<PerCpuMeta>(),
            metadata_alignment: meta_align(),
            stack_size: stack_size(),
            page_alignment: crate::mem::page_size(),
            region_alignment: cpu_area_region_alignment()?,
        },
    )
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BootCpuLayout {
    pub(crate) layout: Layout,
    pub(crate) count: usize,
}

impl BootCpuLayout {
    #[cfg(test)]
    pub(crate) fn test_layout(size: usize) -> Self {
        Self {
            layout: Layout::from_size_align(size, crate::consts::PAGE_SIZE).unwrap(),
            count: 1,
        }
    }

    #[cfg(all(
        feature = "x86_64-elf",
        target_arch = "x86_64",
        not(target_os = "uefi"),
        any(test, target_os = "none")
    ))]
    pub(crate) fn minimum_single_cpu() -> Self {
        let page = crate::consts::PAGE_SIZE;
        let info = calculate_layout(
            1,
            LayoutRequirements {
                data_size: 1,
                metadata_size: size_of::<PerCpuMeta>(),
                metadata_alignment: meta_align(),
                stack_size: size_of::<usize>(),
                page_alignment: page,
                region_alignment: page.max(meta_align()),
            },
        )
        .expect("minimum single-CPU layout must be valid");
        Self {
            layout: info.allocation_layout,
            count: 1,
        }
    }

    fn from_count(count: usize) -> Result<Self, PerCpuLayoutError> {
        Ok(Self {
            layout: layout_info(count)?.allocation_layout,
            count,
        })
    }
}

#[cfg(all(efi, target_arch = "riscv64"))]
pub(crate) fn early_cpu_area_layout(hart_id: usize) -> Result<BootCpuLayout, PerCpuLayoutError> {
    let count = boot_cpu_count(super::cpu_iter::CpuIdIter::for_boot_hart(hart_id), hart_id)?;
    BootCpuLayout::from_count(count)
}

pub(crate) fn boot_cpu_layout() -> Result<BootCpuLayout, PerCpuLayoutError> {
    BootCpuLayout::from_count(cpu_iter::cpu_id_list().count())
}

#[cfg(any(all(efi, target_arch = "riscv64"), test))]
fn boot_cpu_count(
    mut ids: impl Iterator<Item = usize>,
    hart_id: usize,
) -> Result<usize, PerCpuLayoutError> {
    if ids.next() != Some(hart_id) {
        return Err(PerCpuLayoutError::MissingBootHart { hart_id });
    }
    Ok(1 + ids.count())
}

fn calculate_layout(
    cpu_count: usize,
    requirements: LayoutRequirements,
) -> Result<LayoutInfo, PerCpuLayoutError> {
    if cpu_count == 0 {
        return Err(PerCpuLayoutError::EmptyCpuSet);
    }
    let meta_offset =
        checked_align_up_pow2(requirements.data_size, requirements.metadata_alignment)?;
    let metadata_end = meta_offset
        .checked_add(requirements.metadata_size)
        .ok_or(PerCpuLayoutError::AddressOverflow)?;
    let stack_offset = checked_align_up_pow2(metadata_end, requirements.page_alignment)?;
    let stack_end = stack_offset
        .checked_add(requirements.stack_size)
        .ok_or(PerCpuLayoutError::AddressOverflow)?;
    let area_stride = checked_align_up_pow2(stack_end, requirements.region_alignment)?;
    let total_size = area_stride
        .checked_mul(cpu_count)
        .ok_or(PerCpuLayoutError::AddressOverflow)?;
    let allocation_layout = checked_allocation_layout(total_size, requirements.region_alignment)?;

    Ok(LayoutInfo {
        meta_offset,
        stack_offset,
        area_stride,
        allocation_layout,
    })
}

pub(crate) fn cpu_area_stride() -> usize {
    layout_info(allocated_cpu_count())
        .expect("published CPU count must preserve its validated layout")
        .area_stride
}

fn cpu_area_start(cpu_index: usize) -> Option<usize> {
    let cpu_count = allocated_cpu_count();
    if cpu_index >= cpu_count {
        return None;
    }
    let layout = layout_info(cpu_count).ok()?;
    let allocation = cpu_area_region();
    let area_offset = layout.area_stride.checked_mul(cpu_index)?;
    let area_start = allocation.start.checked_add(area_offset)?;
    let area_end = area_start.checked_add(layout.area_stride)?;
    (area_end <= allocation.end).then_some(area_start)
}

pub(crate) fn initialize_cpu_areas(planned: BootCpuLayout, range: core::ops::Range<usize>) {
    debug_assert_eq!(planned.layout.size(), range.len());
    debug_assert!(range.start.is_multiple_of(planned.layout.align()));
    // SAFETY: the committed plan owns the complete writable allocation on the boot CPU.
    unsafe { crate::mem::phys_to_virt(range.start).write_bytes(0, range.len()) };
    set_cpu_area_region(range.start, range.len(), planned.count);
    println!(
        "CPU-local areas allocated at {:#x} - {:#x} ({} CPUs)",
        range.start, range.end, planned.count
    );
}

pub(crate) fn cpu_meta_addr(cpu_index: usize) -> Option<usize> {
    let layout = layout_info(allocated_cpu_count()).ok()?;
    cpu_area_start(cpu_index)?.checked_add(layout.meta_offset)
}

pub(crate) fn cpu_area_phys(cpu_index: usize) -> Option<usize> {
    cpu_area_start(cpu_index)
}

pub(crate) fn cpu_stack_top(cpu_index: usize) -> Option<usize> {
    let layout = layout_info(allocated_cpu_count()).ok()?;
    cpu_area_start(cpu_index)?
        .checked_add(layout.stack_offset)?
        .checked_add(stack_size())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_REQUIREMENTS: LayoutRequirements = LayoutRequirements {
        data_size: 128,
        metadata_size: 64,
        metadata_alignment: 64,
        stack_size: 4096,
        page_alignment: 4096,
        region_alignment: 4096,
    };

    #[test]
    fn extreme_firmware_cpu_count_returns_overflow_without_wrapping() {
        assert!(matches!(
            calculate_layout(usize::MAX, TEST_REQUIREMENTS),
            Err(PerCpuLayoutError::AddressOverflow)
        ));
    }

    #[test]
    fn empty_firmware_cpu_set_is_rejected_before_allocation() {
        assert!(matches!(
            calculate_layout(0, TEST_REQUIREMENTS),
            Err(PerCpuLayoutError::EmptyCpuSet)
        ));
    }

    #[test]
    fn efi_topology_requires_the_active_hart_as_logical_cpu_zero() {
        assert_eq!(boot_cpu_count([7, 1].into_iter(), 7), Ok(2));
        assert_eq!(
            boot_cpu_count([1, 2].into_iter(), 7),
            Err(PerCpuLayoutError::MissingBootHart { hart_id: 7 })
        );
    }

    #[test]
    fn ordinary_layout_keeps_metadata_and_stack_inside_each_area() {
        let layout = calculate_layout(4, TEST_REQUIREMENTS).unwrap();
        assert_eq!(layout.meta_offset, 128);
        assert_eq!(layout.stack_offset, 4096);
        assert_eq!(layout.area_stride, 8192);
        assert_eq!(layout.allocation_layout.size(), 4 * 8192);
        assert_eq!(layout.allocation_layout.align(), 4096);
    }
}
