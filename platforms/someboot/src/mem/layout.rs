//! Checked boot address planning.
//!
//! The planner turns the firmware RAM description, the kernel image extent and
//! the reserved per-CPU area into one value with explicit virtual mappings. It
//! performs no allocation, never writes page tables and never publishes state:
//! an invalid input produces an error before the boot table or `satp`/`CR3` is
//! touched.

use core::ops::Range;

use super::VirtualAddressSpaceLayout;

/// A checked linear `virtual = virt_start + (physical - phys_start)` mapping.
///
/// Conversions are only valid inside the half-open physical interval. Both
/// directions use the same boundary rule, so a request outside the mapping is
/// rejected instead of silently reinterpreting an unrelated address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinearMapping {
    phys_start: usize,
    virt_start: usize,
    size: usize,
}

impl LinearMapping {
    fn new(phys_start: usize, virt_start: usize, size: usize) -> Result<Self, LayoutError> {
        if size == 0 {
            return Err(LayoutError::InvalidRange {
                what: "linear mapping",
            });
        }
        phys_start
            .checked_add(size)
            .ok_or(LayoutError::RangeOverflow {
                what: "linear mapping physical end",
                start: phys_start,
                size,
            })?;
        virt_start
            .checked_add(size)
            .ok_or(LayoutError::RangeOverflow {
                what: "linear mapping virtual end",
                start: virt_start,
                size,
            })?;
        Ok(Self {
            phys_start,
            virt_start,
            size,
        })
    }

    /// Returns the mapped physical interval.
    pub fn phys_range(&self) -> Range<usize> {
        self.phys_start..self.phys_start + self.size
    }

    /// Returns the mapped virtual interval.
    pub fn virt_range(&self) -> Range<usize> {
        self.virt_start..self.virt_start + self.size
    }

    /// Returns the mapped length in bytes.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Converts one physical address inside this mapping.
    pub fn phys_to_virt(&self, paddr: usize) -> Option<usize> {
        self.phys_range()
            .contains(&paddr)
            .then(|| self.virt_start + (paddr - self.phys_start))
    }

    /// Converts one virtual address inside this mapping.
    pub fn virt_to_phys(&self, vaddr: usize) -> Option<usize> {
        self.virt_range()
            .contains(&vaddr)
            .then(|| self.phys_start + (vaddr - self.virt_start))
    }
}

/// Linear transform valid for a window of physical addresses.
///
/// The window spans RAM holes: it only defines the transform, not which bytes
/// are RAM. Page-table setup still consumes the individual RAM ranges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectMapWindow {
    phys_start: usize,
    phys_end: usize,
    virt_start: usize,
}

impl DirectMapWindow {
    /// Returns the physical window that defines this transform.
    pub fn phys_range(&self) -> Range<usize> {
        self.phys_start..self.phys_end
    }

    /// Converts one physical address, if it lies in the window.
    pub fn phys_to_virt(&self, paddr: usize) -> Option<usize> {
        self.phys_range()
            .contains(&paddr)
            .then(|| self.virt_start + (paddr - self.phys_start))
    }

    /// Converts one virtual address, if it lies in the window.
    fn virt_to_phys(&self, vaddr: usize) -> Option<usize> {
        let virt_end = self
            .virt_start
            .checked_add(self.phys_end - self.phys_start)?;
        (self.virt_start..virt_end)
            .contains(&vaddr)
            .then(|| self.phys_start + (vaddr - self.virt_start))
    }
}

/// Architecture constants and policy the planner needs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchLayoutConstraints {
    /// Validated page-table virtual-address split.
    pub address_space: VirtualAddressSpaceLayout,
    /// Page size used for page-aligning mapping extents.
    pub page_size: usize,
    /// Width of one translation window, in bits.
    ///
    /// An interval is representable when it lies entirely in `0..2^bits` or in
    /// `2^usize::BITS - 2^bits..2^usize::BITS`. Sv39 uses 38 bits per window,
    /// four-level x86_64 uses 47, and the AArch64 port programs 16-bit
    /// `TCR_EL1.T0SZ/T1SZ`, so each TTBR window contains 48 address bits.
    pub canonical_half_bits: usize,
    /// Base added to every RAM physical address to form the final direct map.
    /// `None` means this architecture has no page-table RAM direct map.
    pub direct_map_virt_start: Option<usize>,
    /// Final kernel-image virtual start (`VM_LOAD_ADDRESS`).
    pub image_virt_start: usize,
    /// Architecture window added to the CPU area physical start. `None` means
    /// the CPU area uses the RAM direct map.
    pub cpu_area_virt_offset: Option<usize>,
}

/// One validated boot layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BootLayout {
    /// RAM direct-map transform, when one exists.
    pub direct_map: Option<DirectMapWindow>,
    /// Kernel image mapping (page-aligned extents).
    pub image: LinearMapping,
    /// Final virtual mapping of the reserved CPU area.
    pub cpu_area: LinearMapping,
}

impl BootLayout {
    /// Converts one physical address to the final mapping planned at boot.
    ///
    /// The image and CPU-area windows take precedence over the RAM direct map,
    /// because their physical bytes are also covered by the direct-map window.
    pub fn phys_to_virt(&self, paddr: usize) -> Option<usize> {
        self.image
            .phys_to_virt(paddr)
            .or_else(|| self.cpu_area.phys_to_virt(paddr))
            .or_else(|| self.direct_map.and_then(|map| map.phys_to_virt(paddr)))
    }

    /// Converts one planned virtual address back through a mapping window.
    ///
    /// This is a transform-only query: the direct-map window spans RAM holes,
    /// so a successful result is not proof that the physical bytes exist.
    /// Callers that need a mapped address must use
    /// [`Self::virt_to_phys_in_ram`] or another RAM membership check. A
    /// vmalloc or MMIO address outside every window is rejected.
    pub fn virt_to_phys(&self, vaddr: usize) -> Option<usize> {
        self.image
            .virt_to_phys(vaddr)
            .or_else(|| self.cpu_area.virt_to_phys(vaddr))
            .or_else(|| self.direct_map.and_then(|map| map.virt_to_phys(vaddr)))
    }

    /// Converts one planned virtual address and checks the result is in RAM.
    ///
    /// `ram` must contain the authoritative physical RAM ranges. This rejects
    /// a VA whose direct-map transform lands in a sparse-RAM hole even though
    /// it falls inside the direct-map window.
    pub fn virt_to_phys_in_ram(&self, vaddr: usize, ram: &[Range<usize>]) -> Option<usize> {
        let paddr = self.virt_to_phys(vaddr)?;
        ram.iter()
            .any(|range| range.contains(&paddr))
            .then_some(paddr)
    }
}

/// Address layout rejection.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LayoutError {
    /// A mapping or RAM range is empty or has its end below its start.
    #[error("{what} is empty or reversed")]
    InvalidRange {
        /// Which range was invalid.
        what: &'static str,
    },
    /// An address computation overflowed.
    #[error("{what} overflows: start={start:#x}, size={size:#x}")]
    RangeOverflow {
        /// Which computation overflowed.
        what: &'static str,
        /// Starting address of the computation.
        start: usize,
        /// Length that was added.
        size: usize,
    },
    /// A mapping start is not aligned to the configured page size.
    #[error("{what} start {address:#x} is not page aligned")]
    MisalignedRange {
        /// Which range is misaligned.
        what: &'static str,
        /// Rejected start address.
        address: usize,
    },
    /// A reserved range is not covered by the firmware RAM list.
    #[error("{what} {start:#x}..{end:#x} is outside RAM")]
    ReservationOutsideRam {
        /// Which reservation was outside RAM.
        what: &'static str,
        /// Reservation start.
        start: usize,
        /// Reservation end.
        end: usize,
    },
    /// The page size is zero or not a power of two.
    #[error("invalid page size {page_size:#x}")]
    InvalidPageSize {
        /// Rejected page size.
        page_size: usize,
    },
    /// The translation-window width cannot describe a virtual address.
    #[error("invalid canonical half width {half_bits}")]
    InvalidAddressWidth {
        /// Rejected window width.
        half_bits: usize,
    },
    /// A mapped virtual interval is not contained in one translation window.
    #[error("{what} {start:#x}..{end:#x} is not representable with {half_bits}-bit windows")]
    NonCanonicalRange {
        /// Which mapping produced the interval.
        what: &'static str,
        /// Interval start.
        start: usize,
        /// Interval end.
        end: usize,
        /// Translation-window width used for validation.
        half_bits: usize,
    },
    /// Two real RAM ranges overlap.
    #[error("RAM ranges overlap at {start:#x}..{end:#x}")]
    OverlappingRam {
        /// Intersection start.
        start: usize,
        /// Intersection end.
        end: usize,
    },
    /// The firmware RAM list is empty, so no reservation can be contained.
    #[error("the firmware RAM list is empty")]
    EmptyRam,
    /// The reserved CPU area overlaps the kernel image.
    #[error("reserved CPU area {start:#x}..{end:#x} overlaps the kernel image")]
    CpuAreaOverlapsImage {
        /// Intersection start.
        start: usize,
        /// Intersection end.
        end: usize,
    },
    /// No direct map exists and no alias was supplied for the CPU area.
    #[error("the CPU area has neither a RAM direct map nor an architecture alias")]
    MissingCpuAreaMapping,
    /// Two layouts map the same virtual interval to different physical memory.
    #[error("{first} and {second} map {start:#x}..{end:#x} to different memory")]
    VirtualAddressConflict {
        /// First mapping description.
        first: &'static str,
        /// Second mapping description.
        second: &'static str,
        /// Intersection start.
        start: usize,
        /// Intersection end.
        end: usize,
    },
}

/// Plans and validates the boot mappings without touching memory.
///
/// `ram` is the authoritative firmware RAM list (non-empty entries only).
/// `image_phys` and `cpu_area_phys` are physical reservations owned by the
/// boot loader. The returned mappings use page-aligned extents; physical
/// containment is checked against the real RAM list, so padding may not extend
/// the image or CPU area beyond RAM.
pub fn plan_layout(
    constraints: &ArchLayoutConstraints,
    ram: &[Range<usize>],
    image_phys: Range<usize>,
    cpu_area_phys: Range<usize>,
) -> Result<BootLayout, LayoutError> {
    validate_constraints(constraints)?;
    let ram_window = validate_ram(ram)?;
    let image_extent = mapping_extent(image_phys, constraints.page_size, "kernel image")?;
    let cpu_area_extent = mapping_extent(cpu_area_phys, constraints.page_size, "CPU area")?;
    validate_reservations(ram, &image_extent, &cpu_area_extent)?;

    let image = image_mapping(constraints, &image_extent)?;
    let direct_map = direct_map_window(constraints, &ram_window)?;
    validate_image_direct_map(direct_map, &image, &image_extent, ram)?;

    let cpu_area = cpu_area_mapping(constraints, direct_map, &cpu_area_extent)?;
    validate_cpu_area_mapping(constraints, direct_map, &image, &cpu_area, ram)?;

    Ok(BootLayout {
        direct_map,
        image,
        cpu_area,
    })
}

fn validate_constraints(constraints: &ArchLayoutConstraints) -> Result<(), LayoutError> {
    let page_size = constraints.page_size;
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(LayoutError::InvalidPageSize { page_size });
    }
    let half_bits = constraints.canonical_half_bits;
    if half_bits == 0 || half_bits >= usize::BITS as usize {
        return Err(LayoutError::InvalidAddressWidth { half_bits });
    }
    Ok(())
}

/// Validates the RAM list and returns its physical span.
///
/// An empty list is rejected: the image and CPU area still have to be
/// contained in real memory, and a planner that accepts them without any RAM
/// would silently produce mappings that no page-table code can honour.
fn validate_ram(ram: &[Range<usize>]) -> Result<Range<usize>, LayoutError> {
    if ram.is_empty() {
        return Err(LayoutError::EmptyRam);
    }
    let mut min = usize::MAX;
    let mut max = 0usize;
    for (index, range) in ram.iter().enumerate() {
        validate_range(range, "RAM range")?;
        for other in ram.iter().skip(index + 1) {
            if let Some(overlap) = intersection(range, other) {
                return Err(LayoutError::OverlappingRam {
                    start: overlap.start,
                    end: overlap.end,
                });
            }
        }
        min = min.min(range.start);
        max = max.max(range.end);
    }
    Ok(min..max)
}

fn validate_reservations(
    ram: &[Range<usize>],
    image_extent: &Range<usize>,
    cpu_area_extent: &Range<usize>,
) -> Result<(), LayoutError> {
    require_ram_contained(ram, image_extent, "kernel image")?;
    require_ram_contained(ram, cpu_area_extent, "CPU area")?;
    if let Some(overlap) = intersection(image_extent, cpu_area_extent) {
        return Err(LayoutError::CpuAreaOverlapsImage {
            start: overlap.start,
            end: overlap.end,
        });
    }
    Ok(())
}

fn image_mapping(
    constraints: &ArchLayoutConstraints,
    image_extent: &Range<usize>,
) -> Result<LinearMapping, LayoutError> {
    let image = LinearMapping::new(
        image_extent.start,
        constraints.image_virt_start,
        image_extent.len(),
    )?;
    validate_canonical(
        image.virt_range(),
        constraints.canonical_half_bits,
        "kernel image",
    )?;
    require_kernel_range(constraints, image.virt_range(), "kernel image")?;
    Ok(image)
}

fn direct_map_window(
    constraints: &ArchLayoutConstraints,
    ram_window: &Range<usize>,
) -> Result<Option<DirectMapWindow>, LayoutError> {
    let Some(base) = constraints.direct_map_virt_start else {
        return Ok(None);
    };
    let ram_max = ram_window.end;
    let virt_end = base
        .checked_add(ram_max)
        .ok_or(LayoutError::RangeOverflow {
            what: "RAM direct map end",
            start: base,
            size: ram_max,
        })?;
    let virt_start = base
        .checked_add(ram_window.start)
        .ok_or(LayoutError::RangeOverflow {
            what: "RAM direct map start",
            start: base,
            size: ram_window.start,
        })?;
    validate_canonical(
        virt_start..virt_end,
        constraints.canonical_half_bits,
        "RAM direct map",
    )?;
    require_kernel_range(constraints, virt_start..virt_end, "RAM direct map")?;
    Ok(Some(DirectMapWindow {
        phys_start: ram_window.start,
        phys_end: ram_window.end,
        virt_start,
    }))
}

fn validate_image_direct_map(
    direct_map: Option<DirectMapWindow>,
    image: &LinearMapping,
    image_extent: &Range<usize>,
    ram: &[Range<usize>],
) -> Result<(), LayoutError> {
    // The image may be accessed through the direct map as well. That is only
    // legal when both mappings agree on the same PA/VA offset.
    let Some(window) = direct_map else {
        return Ok(());
    };
    let image_virt = image.virt_range();
    let image_direct_start = window
        .phys_to_virt(image_extent.start)
        .expect("reservations are validated against the RAM window");
    // An identical transform makes the image VA the direct-map VA of the same
    // bytes, so there is nothing to reject.
    if image_direct_start == image_virt.start {
        return Ok(());
    }
    // An intersection with the image's own direct range or with the direct
    // range of any RAM segment would install two mappings for one VA.
    for range in ram {
        let start = window
            .phys_to_virt(range.start)
            .expect("every RAM range start is inside the direct-map window");
        let end = start + range.len();
        if let Some(overlap) = intersection(&(start..end), &image_virt) {
            return Err(LayoutError::VirtualAddressConflict {
                first: "kernel image",
                second: "RAM direct map",
                start: overlap.start,
                end: overlap.end,
            });
        }
    }
    Ok(())
}

fn cpu_area_mapping(
    constraints: &ArchLayoutConstraints,
    direct_map: Option<DirectMapWindow>,
    cpu_area_extent: &Range<usize>,
) -> Result<LinearMapping, LayoutError> {
    match constraints.cpu_area_virt_offset {
        Some(offset) => {
            // The alias covers only the reserved CPU extent; it does not create
            // a general `offset + physical address` window.
            let virt_start =
                offset
                    .checked_add(cpu_area_extent.start)
                    .ok_or(LayoutError::RangeOverflow {
                        what: "CPU area virtual start",
                        start: offset,
                        size: cpu_area_extent.start,
                    })?;
            LinearMapping::new(cpu_area_extent.start, virt_start, cpu_area_extent.len())
        }
        None => {
            let Some(window) = direct_map else {
                return Err(LayoutError::MissingCpuAreaMapping);
            };
            let Some(virt_start) = window.phys_to_virt(cpu_area_extent.start) else {
                return Err(LayoutError::MissingCpuAreaMapping);
            };
            LinearMapping::new(cpu_area_extent.start, virt_start, cpu_area_extent.len())
        }
    }
}

fn validate_cpu_area_mapping(
    constraints: &ArchLayoutConstraints,
    direct_map: Option<DirectMapWindow>,
    image: &LinearMapping,
    cpu_area: &LinearMapping,
    ram: &[Range<usize>],
) -> Result<(), LayoutError> {
    validate_canonical(
        cpu_area.virt_range(),
        constraints.canonical_half_bits,
        "CPU area",
    )?;
    require_kernel_range(constraints, cpu_area.virt_range(), "CPU area")?;

    if let Some(overlap) = intersection(&cpu_area.virt_range(), &image.virt_range()) {
        return Err(LayoutError::VirtualAddressConflict {
            first: "CPU area",
            second: "kernel image",
            start: overlap.start,
            end: overlap.end,
        });
    }
    if constraints.cpu_area_virt_offset.is_some()
        && let Some(window) = direct_map
    {
        // The alias must not collide with any RAM segment's direct-map window,
        // not only with the direct mapping of the CPU area's own segment.
        let alias = cpu_area.virt_range();
        for range in ram {
            let Some(start) = window.phys_to_virt(range.start) else {
                continue;
            };
            let end = start + range.len();
            if let Some(overlap) = intersection(&(start..end), &alias) {
                return Err(LayoutError::VirtualAddressConflict {
                    first: "CPU area alias",
                    second: "RAM direct map",
                    start: overlap.start,
                    end: overlap.end,
                });
            }
        }
    }
    Ok(())
}

fn validate_range(range: &Range<usize>, what: &'static str) -> Result<(), LayoutError> {
    if range.start >= range.end {
        return Err(LayoutError::InvalidRange { what });
    }
    Ok(())
}

fn mapping_extent(
    range: Range<usize>,
    page_size: usize,
    what: &'static str,
) -> Result<Range<usize>, LayoutError> {
    validate_range(&range, what)?;
    if !range.start.is_multiple_of(page_size) {
        return Err(LayoutError::MisalignedRange {
            what,
            address: range.start,
        });
    }
    let end = align_up(range.end, page_size).ok_or(LayoutError::RangeOverflow {
        what,
        start: range.end,
        size: page_size,
    })?;
    Ok(range.start..end)
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    value
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
}

fn intersection(left: &Range<usize>, right: &Range<usize>) -> Option<Range<usize>> {
    let start = left.start.max(right.start);
    let end = left.end.min(right.end);
    (start < end).then_some(start..end)
}

fn require_ram_contained(
    ram: &[Range<usize>],
    range: &Range<usize>,
    what: &'static str,
) -> Result<(), LayoutError> {
    // Adjacent `/memory` banks are merged into one allocator range, so a
    // reservation may legally span their shared boundary. Walk the covering
    // ranges instead of requiring one range to contain the whole extent.
    let mut cursor = range.start;
    while cursor < range.end {
        let next = ram
            .iter()
            .filter(|candidate| candidate.start <= cursor && cursor < candidate.end)
            .map(|candidate| candidate.end)
            .max();
        let Some(next) = next else {
            return Err(LayoutError::ReservationOutsideRam {
                what,
                start: range.start,
                end: range.end,
            });
        };
        cursor = next;
    }
    Ok(())
}

/// Tests that a whole interval stays inside one translation window.
///
/// Checking endpoints is not sufficient: an interval that starts in the lower
/// window and ends in the upper one crosses the non-representable hole that no
/// linear page-table mapping can cover.
fn validate_canonical(
    range: Range<usize>,
    half_bits: usize,
    what: &'static str,
) -> Result<(), LayoutError> {
    let lower_end = 1usize << half_bits;
    let upper_start = lower_end.wrapping_neg();
    if range.end <= lower_end || range.start >= upper_start {
        return Ok(());
    }
    Err(LayoutError::NonCanonicalRange {
        what,
        start: range.start,
        end: range.end,
        half_bits,
    })
}

fn require_kernel_range(
    constraints: &ArchLayoutConstraints,
    range: Range<usize>,
    what: &'static str,
) -> Result<(), LayoutError> {
    let kernel = constraints.address_space.kernel();
    if kernel.start <= range.start && range.end <= kernel.end {
        return Ok(());
    }
    Err(LayoutError::VirtualAddressConflict {
        first: what,
        second: "kernel address space",
        start: range.start,
        end: range.end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 0x1000;
    const PAGE_OFFSET: usize = 0xffff_ffc0_0000_0000;
    const IMAGE_VADDR: usize = 0xffff_ffff_8000_0000;
    const KERNEL_RANGE: usize = 0xffff_0000_0000_0000;

    fn constraints(direct_map: Option<usize>, cpu_alias: Option<usize>) -> ArchLayoutConstraints {
        ArchLayoutConstraints {
            address_space: VirtualAddressSpaceLayout::try_new(0..0, KERNEL_RANGE..usize::MAX)
                .unwrap(),
            page_size: PAGE,
            canonical_half_bits: 38,
            direct_map_virt_start: direct_map,
            image_virt_start: IMAGE_VADDR,
            cpu_area_virt_offset: cpu_alias,
        }
    }

    fn image_at(start: usize) -> Range<usize> {
        start..start + 0x20_0000
    }

    fn cpu_area_at(start: usize) -> Range<usize> {
        start..start + 4 * PAGE
    }

    #[test]
    fn contiguous_ram_places_the_cpu_area_in_the_direct_map() {
        let ram = [0x8000_0000..0x8800_0000];
        let layout = plan_layout(
            &constraints(Some(PAGE_OFFSET), None),
            &ram,
            image_at(0x8020_0000),
            cpu_area_at(0x8040_0000),
        )
        .unwrap();

        assert_eq!(layout.cpu_area.phys_range(), cpu_area_at(0x8040_0000));
        assert_eq!(
            layout.cpu_area.virt_range().start,
            PAGE_OFFSET + 0x8040_0000
        );
        assert_eq!(layout.image.virt_range().start, IMAGE_VADDR);
        assert_eq!(
            layout.image.virt_to_phys(IMAGE_VADDR + 0x1000),
            Some(0x8020_1000)
        );
        assert_eq!(
            layout.cpu_area.virt_to_phys(PAGE_OFFSET + 0x8040_0000),
            Some(0x8040_0000)
        );
        assert_eq!(layout.direct_map.unwrap().phys_range(), ram[0].clone());
    }

    #[test]
    fn layout_conversions_use_only_the_planned_windows() {
        let ram = [0x8000_0000..0x8800_0000];
        let layout = plan_layout(
            &constraints(Some(PAGE_OFFSET), None),
            &ram,
            image_at(0x8020_0000),
            cpu_area_at(0x8040_0000),
        )
        .unwrap();

        assert_eq!(layout.phys_to_virt(0x8020_1000), Some(IMAGE_VADDR + 0x1000));
        assert_eq!(
            layout.phys_to_virt(0x8040_0000),
            Some(PAGE_OFFSET + 0x8040_0000)
        );
        assert_eq!(
            layout.phys_to_virt(0x8100_0000),
            Some(PAGE_OFFSET + 0x8100_0000)
        );
        assert_eq!(layout.phys_to_virt(0x9000_0000), None);

        assert_eq!(layout.virt_to_phys(IMAGE_VADDR + 0x1000), Some(0x8020_1000));
        assert_eq!(
            layout.virt_to_phys(PAGE_OFFSET + 0x8100_0000),
            Some(0x8100_0000)
        );
        assert_eq!(layout.virt_to_phys(PAGE_OFFSET + 0x9000_0000), None);
        assert_eq!(layout.virt_to_phys(IMAGE_VADDR + 0x40_0000), None);
    }

    #[test]
    fn ram_membership_rejects_direct_map_holes() {
        let ram = [0x8000_0000..0x8800_0000, 0x20_0000_0000..0x24_0000_0000];
        let layout = plan_layout(
            &constraints(Some(PAGE_OFFSET), None),
            &ram,
            image_at(0x8020_0000),
            cpu_area_at(0x20_1000_0000),
        )
        .unwrap();

        // The direct-map window spans the hole between the two RAM ranges.
        let hole_vaddr = PAGE_OFFSET + 0x9000_0000;
        assert_eq!(layout.virt_to_phys(hole_vaddr), Some(0x9000_0000));
        assert_eq!(layout.virt_to_phys_in_ram(hole_vaddr, &ram), None);

        assert_eq!(
            layout.virt_to_phys_in_ram(PAGE_OFFSET + 0x8100_0000, &ram),
            Some(0x8100_0000)
        );
        assert_eq!(
            layout.virt_to_phys_in_ram(PAGE_OFFSET + 0x21_0000_0000, &ram),
            Some(0x21_0000_0000)
        );
    }

    #[test]
    fn sparse_and_unsorted_ram_keeps_one_direct_map_window() {
        // The FML13V03 layout: low DDR ends at 0x4_8000_0000 and the second
        // NUMA node starts at 128 GiB.
        let ram = [0x20_0000_0000..0x24_0000_0000, 0x8000_0000..0x4_8000_0000];
        let layout = plan_layout(
            &constraints(Some(PAGE_OFFSET), None),
            &ram,
            image_at(0x8020_0000),
            cpu_area_at(0x20_1000_0000),
        )
        .unwrap();

        assert_eq!(
            layout.cpu_area.virt_range().start,
            PAGE_OFFSET + 0x20_1000_0000
        );
        let window = layout.direct_map.unwrap();
        assert_eq!(window.phys_range(), 0x8000_0000..0x24_0000_0000);
        assert_eq!(
            window.phys_to_virt(0x20_2000_0000),
            Some(PAGE_OFFSET + 0x20_2000_0000)
        );
    }

    #[test]
    fn image_ending_at_the_top_of_ram_is_still_planned() {
        // The extent is half-open: its exclusive end equals the top of RAM
        // here and must not be converted as if it were a mapped byte.
        let ram = [0x8000_0000..0x4_8000_0000];
        let layout = plan_layout(
            &constraints(Some(PAGE_OFFSET), None),
            &ram,
            0x4_7f00_0000..0x4_8000_0000,
            cpu_area_at(0x8040_0000),
        )
        .unwrap();

        assert_eq!(layout.image.phys_range(), 0x4_7f00_0000..0x4_8000_0000);
        assert_eq!(
            layout.image.virt_range(),
            IMAGE_VADDR..IMAGE_VADDR + 0x0100_0000
        );
    }

    #[test]
    fn cpu_area_inside_the_image_mapping_extent_is_rejected() {
        // Callers pass the extent the page table actually maps. The image
        // occupies 0x8020_0000..0x8040_0000 here, so a reserved CPU area in
        // that tail must not be accepted even though it is outside the image's
        // own bytes.
        let ram = [0x8000_0000..0x8800_0000];
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                image_at(0x8020_0000),
                0x8038_0000..0x8038_4000,
            ),
            Err(LayoutError::CpuAreaOverlapsImage {
                start: 0x8038_0000,
                end: 0x8038_4000,
            })
        );
    }

    #[test]
    fn invalid_ranges_and_overlapping_ram_are_rejected() {
        let ram = [0x8000_0000..0x8800_0000];
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                image_at(0x8020_0000),
                0x8040_0000..0x8040_0000,
            ),
            Err(LayoutError::InvalidRange { what: "CPU area" })
        );
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                0x8040_0000..0x8020_0000,
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::InvalidRange {
                what: "kernel image"
            })
        );
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &[0x8000_0000..0x8800_0000, 0x8700_0000..0x8900_0000],
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::OverlappingRam {
                start: 0x8700_0000,
                end: 0x8800_0000,
            })
        );
    }

    #[test]
    fn reservations_and_their_page_aligned_extents_must_stay_inside_ram() {
        let ram = [0x8000_0000..0x8800_0000];
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                image_at(0x8020_0000),
                cpu_area_at(0x8800_0000),
            ),
            Err(LayoutError::ReservationOutsideRam {
                what: "CPU area",
                start: 0x8800_0000,
                end: 0x8800_4000,
            })
        );
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                image_at(0x8020_0000),
                0x8800_0000 - PAGE..0x8800_0000 + PAGE,
            ),
            Err(LayoutError::ReservationOutsideRam {
                what: "CPU area",
                start: 0x87ff_f000,
                end: 0x8800_1000,
            })
        );
    }

    #[test]
    fn direct_map_end_may_not_overflow_the_address_space() {
        // Sv39 direct map starts at 0xffff_ffc0_0000_0000; 2^38 bytes reach
        // the end of the address space.
        let ram = [0usize..1 << 38];
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::RangeOverflow {
                what: "RAM direct map end",
                start: PAGE_OFFSET,
                size: 1 << 38,
            })
        );
    }

    #[test]
    fn alias_mapping_is_bounded_to_the_cpu_area() {
        let ram = [0x8000_0000..0x8800_0000];
        const ALIAS: usize = 0xffff_ffd0_0000_0000;
        let layout = plan_layout(
            &constraints(None, Some(ALIAS)),
            &ram,
            image_at(0x8020_0000),
            cpu_area_at(0x8040_0000),
        )
        .unwrap();

        assert_eq!(
            layout.cpu_area.virt_to_phys(ALIAS + 0x8040_0000),
            Some(0x8040_0000)
        );
        assert_eq!(
            layout.cpu_area.virt_to_phys(ALIAS + 0x8040_0000 + 4 * PAGE),
            None
        );
        assert_eq!(layout.cpu_area.virt_to_phys(ALIAS + 0x8000_0000), None);
        assert_eq!(
            plan_layout(
                &constraints(None, None),
                &ram,
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::MissingCpuAreaMapping)
        );
    }

    #[test]
    fn image_and_alias_virtual_windows_may_not_overlap_direct_map() {
        // `PAGE_OFFSET + 0x3f_8000_0000 == IMAGE_VADDR`: only a scan of every
        // sparse segment can see that segment mapping onto the image VA.
        let ram = [0x8000_0000..0x8800_0000, 0x3f_8000_0000..0x3f_8000_1000];
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), None),
                &ram,
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::VirtualAddressConflict {
                first: "kernel image",
                second: "RAM direct map",
                start: IMAGE_VADDR,
                end: IMAGE_VADDR + PAGE,
            })
        );

        // An aliased CPU area may not collide with any RAM segment either.
        const ALIAS: usize = PAGE_OFFSET;
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), Some(ALIAS)),
                &[0x8000_0000..0x8800_0000],
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::VirtualAddressConflict {
                first: "CPU area alias",
                second: "RAM direct map",
                start: PAGE_OFFSET + 0x8040_0000,
                end: PAGE_OFFSET + 0x8040_4000,
            })
        );
    }

    #[test]
    fn canonical_endpoints_may_not_span_the_non_canonical_hole() {
        // Sv39 windows are 0..2^38 and 2^64-2^38..2^64. Endpoints on both sides
        // of the hole are individually representable, but one linear mapping
        // cannot cover the interval between them.
        let upper_start = !((1usize << 38) - 1);
        let ram = [0usize..upper_start + PAGE];
        let mut constraints = constraints(Some(0), None);
        constraints.address_space =
            VirtualAddressSpaceLayout::try_new(0..0, 0..usize::MAX).unwrap();

        assert_eq!(
            plan_layout(
                &constraints,
                &ram,
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::NonCanonicalRange {
                what: "RAM direct map",
                start: 0,
                end: upper_start + PAGE,
                half_bits: 38,
            })
        );
    }

    #[test]
    fn invalid_page_size_address_width_and_alignment_overflow_are_rejected() {
        let ram = [0x8000_0000..0x8800_0000];
        let mut bad = constraints(Some(PAGE_OFFSET), None);
        bad.page_size = 3;
        assert_eq!(
            plan_layout(&bad, &ram, image_at(0x8020_0000), cpu_area_at(0x8040_0000)),
            Err(LayoutError::InvalidPageSize { page_size: 3 })
        );

        let mut bad = constraints(Some(PAGE_OFFSET), None);
        bad.canonical_half_bits = 0;
        assert_eq!(
            plan_layout(&bad, &ram, image_at(0x8020_0000), cpu_area_at(0x8040_0000)),
            Err(LayoutError::InvalidAddressWidth { half_bits: 0 })
        );

        let mut constraints = constraints(Some(0), None);
        constraints.canonical_half_bits = 63;
        let ram = [0usize..0x1000_0000];
        assert_eq!(
            plan_layout(
                &constraints,
                &ram,
                0x8020_0000..0x8040_0000,
                usize::MAX & !(PAGE - 1)..usize::MAX,
            ),
            Err(LayoutError::RangeOverflow {
                what: "CPU area",
                start: usize::MAX,
                size: PAGE,
            })
        );
    }

    #[test]
    fn empty_ram_list_is_rejected_even_with_a_cpu_area_alias() {
        let ram: &[Range<usize>] = &[];
        assert_eq!(
            plan_layout(
                &constraints(Some(PAGE_OFFSET), Some(PAGE_OFFSET)),
                ram,
                image_at(0x8020_0000),
                cpu_area_at(0x8040_0000),
            ),
            Err(LayoutError::EmptyRam)
        );
    }
}
