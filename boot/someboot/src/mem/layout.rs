//! Address relationships for one candidate boot inventory.

use core::ops::Range;

use super::{
    BootMapView, MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType, NoMapError,
    is_mappable_ram, kimage_mapping_cover, mmu::boot_table_range, no_map::page_range, overlaps,
};
use crate::{
    ArchTrait,
    arch::Arch,
    consts::{PAGE_SIZE, VM_LOAD_ADDRESS},
};

#[derive(Debug)]
pub(crate) struct LinearMapping {
    pub(crate) phys: Range<usize>,
    pub(crate) virt: Range<usize>,
}

impl LinearMapping {
    fn new(phys: Range<usize>, start: usize) -> Result<Self, NoMapError> {
        let end = start
            .checked_add(phys.len())
            .ok_or(NoMapError::InvalidRange)?;
        Ok(Self {
            phys,
            virt: start..end,
        })
    }

    pub(crate) fn phys_to_virt(&self, pa: usize) -> Option<usize> {
        if !self.phys.contains(&pa) {
            return None;
        }
        self.virt
            .start
            .checked_add(pa.checked_sub(self.phys.start)?)
    }

    fn virt_to_phys(&self, va: usize) -> Option<usize> {
        if !self.virt.contains(&va) {
            return None;
        }
        self.phys
            .start
            .checked_add(va.checked_sub(self.virt.start)?)
    }
}

/// The envelope bounds arithmetic only. The inventory owns RAM membership.
#[derive(Debug)]
pub(crate) struct DirectMapWindow {
    phys: Range<usize>,
    pub(crate) offset: usize,
}

impl DirectMapWindow {
    pub(crate) fn is_direct(&self, mapping: &LinearMapping) -> bool {
        mapping.phys.start.checked_add(self.offset) == Some(mapping.virt.start)
    }

    fn project(&self, range: &Range<usize>) -> Result<Range<usize>, NoMapError> {
        let shift = |pa: usize| pa.checked_add(self.offset).ok_or(NoMapError::InvalidRange);
        Ok(shift(range.start)?..shift(range.end)?)
    }
}

#[derive(Debug)]
pub(crate) struct BootLayout {
    pub(crate) image: LinearMapping,
    pub(crate) direct_map: DirectMapWindow,
    pub(crate) cpu_area: LinearMapping,
}

impl BootLayout {
    pub(super) fn phys_to_virt(&self, pa: usize) -> *mut u8 {
        self.image
            .phys_to_virt(pa)
            .or_else(|| self.cpu_area.phys_to_virt(pa))
            .or_else(|| pa.checked_add(self.direct_map.offset))
            .map_or(core::ptr::null_mut(), |va| va as *mut u8)
    }

    pub(crate) fn virt_to_phys(&self, va: usize, map: &[MemoryDescriptor]) -> Option<usize> {
        let pa = self
            .image
            .virt_to_phys(va)
            .or_else(|| self.cpu_area.virt_to_phys(va))
            .or_else(|| {
                let pa = va.checked_sub(self.direct_map.offset)?;
                self.direct_map.phys.contains(&pa).then_some(pa)
            })?;
        is_mappable_ram(descriptor_at(map, pa)?).then_some(pa)
    }

    pub(super) fn boot_address_to_phys(
        &self,
        va: usize,
        map: &[MemoryDescriptor],
    ) -> Option<usize> {
        if let Some(pa) = self.virt_to_phys(va, map) {
            return Some(pa);
        }

        let io_offset = super::__io(0) as usize;
        let Some(pa) = va.checked_sub(io_offset) else {
            // Some callers already supply a low physical address.
            return (descriptor_at(map, va)?.mapping != MemoryMapping::NoMap).then_some(va);
        };
        let valid_io = if io_offset == self.direct_map.offset {
            descriptor_at(map, pa)?.mapping.cache() == Some(MemoryCache::Device)
        } else {
            // LoongArch DMW0 bypasses page tables. Decoding an explicit I/O
            // alias checks only the segment and physical width. It creates no
            // mapping and grants no access. NoMap still excludes the range
            // from software direct mappings and RAM allocation.
            Arch::canonicalize_paddr(va) == pa
        };
        valid_io.then_some(pa)
    }
}

fn descriptor_at(map: &[MemoryDescriptor], pa: usize) -> Option<&MemoryDescriptor> {
    let index = map.partition_point(|entry| entry.physical_start <= pa);
    let entry = map.get(index.checked_sub(1)?)?;
    (pa.checked_sub(entry.physical_start)? < entry.size_in_bytes).then_some(entry)
}

/// Re-read the ordered view for each placement, including any tentative UART edit.
/// Only the checked address ranges survive the borrow of the firmware inventory.
pub(crate) fn plan_layout(
    map: BootMapView<'_>,
    kernel: Range<usize>,
    percpu: Range<usize>,
) -> Result<BootLayout, NoMapError> {
    let space = super::virtual_address_space()
        .map_err(|_| NoMapError::InvalidRange)?
        .kernel();
    let offset = super::__va(0) as usize;
    let cpu_offset = Arch::cpu_area_phys_to_virt(0) as usize;
    if space.is_empty()
        || [VM_LOAD_ADDRESS, offset, cpu_offset]
            .iter()
            .any(|v| !v.is_multiple_of(PAGE_SIZE))
    {
        return Err(NoMapError::InvalidRange);
    }

    let ram = ram_bounds(map)?;
    let kernel = kimage_mapping_cover(kernel)?;
    let percpu = page_range(percpu)?;
    let image_ram = |entry: &MemoryDescriptor| {
        entry.memory_type == MemoryType::KImage && is_mappable_ram(entry)
    };
    if overlaps(&kernel, &percpu)
        || !covered_by(map, &kernel, image_ram)
        || !covered_by(map, &percpu, super::ram::is_boot_ram)
    {
        return Err(NoMapError::ReservationConflict);
    }

    let image = LinearMapping::new(kernel, VM_LOAD_ADDRESS)?;
    let direct_map = DirectMapWindow { phys: ram, offset };
    let cpu_start = percpu
        .start
        .checked_add(cpu_offset)
        .ok_or(NoMapError::InvalidRange)?;
    let cpu_area = LinearMapping::new(percpu, cpu_start)?;
    let layout = BootLayout {
        image,
        direct_map,
        cpu_area,
    };
    validate_windows(&layout, map, space)?;
    Ok(layout)
}

fn ram_bounds(map: BootMapView<'_>) -> Result<Range<usize>, NoMapError> {
    let mut first = None;
    let mut last = 0;
    let mut previous_end = 0;
    for entry in map.iter() {
        let start = entry.physical_start;
        let end = start
            .checked_add(entry.size_in_bytes)
            .ok_or(NoMapError::InvalidRange)?;
        if start < previous_end || end == start {
            return Err(NoMapError::InvalidRange);
        }
        previous_end = end;
        if is_mappable_ram(entry) {
            first.get_or_insert(start);
            last = end;
        }
    }
    Ok(first.ok_or(NoMapError::InvalidRange)?..last)
}

pub(super) fn covered_by(
    map: BootMapView<'_>,
    pages: &Range<usize>,
    eligible: impl Fn(&MemoryDescriptor) -> bool,
) -> bool {
    let mut cursor = pages.start;
    for entry in map.iter() {
        let Some(end) = entry.physical_start.checked_add(entry.size_in_bytes) else {
            return false;
        };
        if end <= cursor {
            continue;
        }
        if entry.physical_start > cursor || !eligible(entry) {
            return false;
        }
        if end >= pages.end {
            return true;
        }
        cursor = end;
    }
    false
}

fn validate_windows(
    layout: &BootLayout,
    map: BootMapView<'_>,
    space: Range<usize>,
) -> Result<(), NoMapError> {
    let BootLayout {
        image,
        direct_map,
        cpu_area,
    } = layout;
    let direct = direct_map.project(&direct_map.phys)?;
    if overlaps(&image.virt, &cpu_area.virt) {
        return Err(NoMapError::ReservationConflict);
    }
    // Equal offsets preserve physical disjointness. For a distinct alias, only
    // the actual RAM segments occupy virtual addresses inside the envelope.
    for mapping in [image, cpu_area] {
        if direct_map.is_direct(mapping) || !overlaps(&mapping.virt, &direct) {
            continue;
        }
        for entry in map.iter().filter(|entry| is_mappable_ram(entry)) {
            let start = entry.physical_start;
            let end = start
                .checked_add(entry.size_in_bytes)
                .ok_or(NoMapError::InvalidRange)?;
            if overlaps(&mapping.virt, &direct_map.project(&(start..end))?) {
                return Err(NoMapError::ReservationConflict);
            }
        }
    }
    let check = |range: &Range<usize>| {
        if range.start < space.start || range.end > space.end {
            return Err(NoMapError::InvalidRange);
        }
        boot_table_range(range.start, range.len()).map(|_| ())
    };
    check(&image.virt)?;
    #[cfg(not(target_arch = "loongarch64"))]
    {
        check(&direct)?;
        check(&cpu_area.virt)?;
    }
    // The cached DMW is sized by physical address bits, independently of VALEN.
    #[cfg(target_arch = "loongarch64")]
    if !crate::arch::dmw_contains(&direct_map.phys) || !direct_map.is_direct(cpu_area) {
        return Err(NoMapError::InvalidRange);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BootMapView, MemoryDescriptor, MemoryType, NoMapError, plan_layout};
    use crate::{
        consts::{KERNEL_LOAD_ADDRESS as IMAGE, PAGE_SIZE as PAGE},
        mem::{__va, MemoryCache, MemoryMapping},
    };

    fn page(start: usize, owner: MemoryType) -> MemoryDescriptor {
        MemoryDescriptor::new_with_range(start..start + PAGE, owner)
    }

    #[test]
    fn boot_reservations_require_full_pages_of_eligible_memory() {
        let device = IMAGE + PAGE;
        let excluded = device + PAGE;
        let cpu = excluded + PAGE;
        let split = cpu + PAGE / 2;
        let mapped = |cache, writable| MemoryMapping::Mapped {
            cache,
            writable,
            executable: false,
        };
        let mut map = [
            page(IMAGE, MemoryType::KImage),
            page(device, MemoryType::FirmwareRuntime),
            page(excluded, MemoryType::Reserved),
            MemoryDescriptor::new_with_range(cpu..split, MemoryType::Free),
            MemoryDescriptor::new_with_range(split..cpu + PAGE, MemoryType::Free),
        ];
        map[1].mapping = mapped(MemoryCache::Device, true);
        map[2].mapping = MemoryMapping::NoMap;
        // Only page rounding brings the second Free descriptor into the request.
        let plan = |map: &[MemoryDescriptor]| {
            plan_layout(BootMapView::new(map), IMAGE..IMAGE + PAGE, cpu + 1..split)
        };
        let layout = plan(&map).unwrap();
        assert_eq!(layout.cpu_area.phys, cpu..cpu + PAGE);
        assert_eq!(layout.virt_to_phys(__va(IMAGE) as usize, &map), Some(IMAGE));
        for pa in [device, excluded] {
            assert_eq!(
                layout.virt_to_phys(__va(pa) as usize, &map),
                None,
                "{pa:#x}"
            );
        }

        let decode = |va| layout.boot_address_to_phys(va, &map);
        assert_eq!(decode(crate::mem::__io(device) as usize), Some(device));
        assert_eq!(decode(IMAGE), Some(IMAGE));
        assert_eq!(decode(excluded), None);
        assert_eq!(decode(__va(excluded) as usize), None);
        assert_eq!(decode(__va(cpu + PAGE) as usize), None);
        #[cfg(target_arch = "loongarch64")]
        {
            use crate::{ArchTrait, arch::Arch};

            let io = Arch::ioremap_device(excluded, PAGE).unwrap() as usize;
            let invalid = io | (1usize << loongArch64::cpu::get_palen().min(48));
            assert_eq!(layout.virt_to_phys(io, &map), None);
            assert_eq!(decode(invalid), None);
            assert_eq!(decode(io), Some(excluded));
        }

        let conflict = Some(NoMapError::ReservationConflict);
        let mut wrong_image = map.clone();
        wrong_image[0].memory_type = MemoryType::Reserved;
        assert_eq!(plan(&wrong_image).err(), conflict);
        let mut gap = map.clone();
        gap[4] = MemoryDescriptor::new_with_range(split + 1..cpu + PAGE, MemoryType::Free);
        assert_eq!(plan(&gap).err(), conflict);
        for mapping in [
            MemoryMapping::NoMap,
            mapped(MemoryCache::Normal, false),
            mapped(MemoryCache::Uncached, true),
        ] {
            map[4].mapping = mapping;
            assert_eq!(plan(&map).err(), conflict, "{mapping:?}");
        }
    }

    #[cfg(target_arch = "loongarch64")]
    #[test]
    fn dmw_ram_ends_at_the_physical_limit_and_bypasses_boot_tables() {
        use crate::{ArchTrait, arch, mem::mmu::MappingInputs};

        let palen = loongArch64::cpu::get_palen();
        let limit = 1usize << palen.min(48);
        let cpu = IMAGE + PAGE;
        let mut map = [
            page(IMAGE, MemoryType::KImage),
            page(cpu, MemoryType::Free),
            page(limit - PAGE, MemoryType::Ram),
        ];
        let plan = |map: &[MemoryDescriptor]| {
            plan_layout(BootMapView::new(map), IMAGE..IMAGE + PAGE, cpu..cpu + PAGE)
        };
        let layout = plan(&map).unwrap();
        let last = limit - 1;
        assert_eq!(layout.virt_to_phys(__va(last) as usize, &map), Some(last));
        let inputs = MappingInputs {
            layout: &layout,
            excluded: &crate::mem::NoMapRegions::default(),
            native_stack: None,
        };
        let mut mapped_image = false;
        arch::visit_boot_mappings(BootMapView::new(&map), &inputs, |_, config| {
            assert_eq!(config.vaddr.as_usize(), super::VM_LOAD_ADDRESS);
            assert_eq!(config.size, PAGE);
            mapped_image = true;
            Ok::<_, NoMapError>(())
        })
        .unwrap();
        assert!(mapped_image);

        // Losing the invalid high bits would admit a new bank just above the CPU area.
        let malformed = 0x9001_0000_0000_0000 | (cpu + PAGE);
        for start in [limit, arch::Arch::canonicalize_paddr(malformed)] {
            map[2] = page(start, MemoryType::Ram);
            assert_eq!(
                plan(&map).err(),
                Some(NoMapError::InvalidRange),
                "PALEN={palen}, start={start:#x}"
            );
        }
    }

    #[cfg(any(target_arch = "x86_64", all(target_arch = "riscv64", any(uspace, hv))))]
    #[test]
    fn image_alias_fits_a_direct_map_hole_but_conflicts_with_ram() {
        use super::VM_LOAD_ADDRESS;

        let offset = __va(0) as usize;
        let hole = VM_LOAD_ADDRESS - offset;
        let cpu = IMAGE + PAGE;
        let mut map = [
            page(IMAGE, MemoryType::KImage),
            page(cpu, MemoryType::Free),
            page(hole + PAGE, MemoryType::Ram),
        ];
        let plan = |map: &[MemoryDescriptor]| {
            plan_layout(BootMapView::new(map), IMAGE..IMAGE + PAGE, cpu..cpu + PAGE)
        };
        let layout = plan(&map).unwrap();
        assert_eq!(layout.phys_to_virt(IMAGE + 1) as usize, VM_LOAD_ADDRESS + 1);
        assert_eq!(layout.phys_to_virt(cpu), __va(cpu));
        assert_eq!(layout.phys_to_virt(hole + PAGE), __va(hole + PAGE));
        assert_eq!(
            layout.virt_to_phys(VM_LOAD_ADDRESS + 1, &map),
            Some(IMAGE + 1)
        );

        // A device BAR discovered after boot may need a separate kernel VA.
        let device = cpu + PAGE;
        let limit = usize::MAX - offset + 1;
        let high_device = limit + 0x1000_0000;
        let kernel = crate::mem::virtual_address_space().unwrap().kernel();
        assert_eq!(layout.phys_to_virt(device), __va(device));
        assert!(!kernel.contains(&0));
        assert!(layout.phys_to_virt(high_device).is_null());

        map[2] = MemoryDescriptor::new_with_range(hole..hole + 2 * PAGE, MemoryType::Ram);
        assert_eq!(plan(&map).unwrap_err(), NoMapError::ReservationConflict);

        // The last byte fits, but the exclusive end overflows after projection.
        map[2] = page(limit - PAGE, MemoryType::Ram);
        assert_eq!(plan(&map).unwrap_err(), NoMapError::InvalidRange);
        map[2].physical_start = usize::MAX - (PAGE - 1);
        assert_eq!(plan(&map).unwrap_err(), NoMapError::InvalidRange);
    }
}
