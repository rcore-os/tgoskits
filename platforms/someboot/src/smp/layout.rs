//! Runtime allocation geometry for CPU areas, metadata, and boot stacks.

use core::{
    alloc::Layout,
    mem::{align_of, size_of},
};

use super::{
    CpuBootSync, PerCpuLayoutError, PerCpuMeta, allocate_cpu_area_region, allocated_cpu_count,
    checked_align_up_pow2, checked_allocation_layout, cpu_area_region, cpu_area_region_alignment,
    cpu_area_template_size, cpu_count, meta_align, set_cpu_area_region,
};
use crate::mem::stack_size;

#[derive(Clone, Copy, Debug)]
struct LayoutRequirements {
    data_size: usize,
    metadata_size: usize,
    metadata_alignment: usize,
    boot_sync_size: usize,
    boot_sync_alignment: usize,
    stack_size: usize,
    page_alignment: usize,
    region_alignment: usize,
}

#[derive(Clone, Copy, Debug)]
struct LayoutInfo {
    meta_offset: usize,
    boot_sync_offset: usize,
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
            boot_sync_size: size_of::<CpuBootSync>(),
            boot_sync_alignment: align_of::<CpuBootSync>(),
            stack_size: stack_size(),
            page_alignment: crate::mem::page_size(),
            region_alignment: cpu_area_region_alignment()?,
        },
    )
}

#[cfg(all(efi, target_arch = "riscv64"))]
pub(crate) fn early_cpu_area_layout(hart_id: usize) -> Result<Layout, PerCpuLayoutError> {
    let count = boot_cpu_count(super::cpu_iter::CpuIdIter::for_boot_hart(hart_id), hart_id)?;
    Ok(layout_info(count)?.allocation_layout)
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
    let boot_sync_offset = checked_align_up_pow2(metadata_end, requirements.boot_sync_alignment)?;
    let boot_sync_end = boot_sync_offset
        .checked_add(requirements.boot_sync_size)
        .ok_or(PerCpuLayoutError::AddressOverflow)?;
    let stack_offset = checked_align_up_pow2(boot_sync_end, requirements.page_alignment)?;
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
        boot_sync_offset,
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

pub fn allocate_cpu_areas() {
    println!("Reserving CPU-local areas");
    let cpu_count = cpu_count();
    let layout = layout_info(cpu_count)
        .unwrap_or_else(|error| panic!("invalid firmware CPU-area layout: {error}"));
    let total_size = layout.allocation_layout.size();

    println!("CPU-local area stride: {:#x} bytes", layout.area_stride);
    println!("Total CPU-local allocation: {total_size:#x} bytes ({cpu_count} CPUs)");

    let region_start = allocate_cpu_area_region(layout.allocation_layout);
    set_cpu_area_region(region_start, total_size, cpu_count);

    println!(
        "CPU-local areas allocated at {:#x} - {:#x}",
        cpu_area_region().start,
        cpu_area_region().end
    );
}

pub(crate) fn cpu_meta_addr(cpu_index: usize) -> Option<usize> {
    let layout = layout_info(allocated_cpu_count()).ok()?;
    cpu_area_start(cpu_index)?.checked_add(layout.meta_offset)
}

pub(crate) fn cpu_boot_sync_addr(cpu_index: usize) -> Option<usize> {
    let layout = layout_info(allocated_cpu_count()).ok()?;
    cpu_area_start(cpu_index)?.checked_add(layout.boot_sync_offset)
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
        boot_sync_size: 4,
        boot_sync_alignment: 4,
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
        assert_eq!(layout.boot_sync_offset, 192);
        assert_eq!(layout.stack_offset, 4096);
        assert_eq!(layout.area_stride, 8192);
        assert_eq!(layout.allocation_layout.size(), 4 * 8192);
        assert_eq!(layout.allocation_layout.align(), 4096);
    }
}
