//! RISC-V UEFI clock and page ownership policy for a validated device tree.

use core::{borrow::Borrow, ops::Range};

use fdt_validation::{MemoryReservation, ValidatedFdt};
use someboot::no_map::{MemoryMap, NoMapError, plan_efi_reservations};
use thiserror::Error;
use uefi_raw::table::boot::{MemoryAttribute, MemoryDescriptor, MemoryType};

const EFI_PAGE_SIZE: u64 = uefi_raw::table::boot::PAGE_SIZE as u64;
/// Bound the loader's page allocation handles independently of kernel map slots.
pub(crate) const MAX_PAGE_CLAIMS: usize = 512;
type PageClaims = heapless::Vec<Range<u64>, MAX_PAGE_CLAIMS>;

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub(crate) enum ImageError {
    #[error(transparent)]
    Invalid(#[from] fdt_validation::DtbError),
    #[error("missing or invalid RISC-V timebase")]
    Timebase,
    #[error("EFI memory map does not protect DTB reservation {0:?}")]
    UnprotectedReservation(MemoryReservation),
    #[error(transparent)]
    Layout(NoMapError),
    #[error("EFI memory inventory failed: {0:?}")]
    Inventory(uefi_raw::Status),
    #[error("DTB reservation capacity exceeded")]
    OutOfResources,
}

pub(crate) struct BootFdt<'a> {
    tree: ValidatedFdt<'a>,
    pub(crate) timebase: u64,
}

impl<'a> BootFdt<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self, ImageError> {
        let tree = ValidatedFdt::parse(bytes)?;
        let timebase =
            fdt_validation::riscv_timebase_frequency(&tree.as_fdt()).ok_or(ImageError::Timebase)?;
        Ok(Self { tree, timebase })
    }

    #[cfg(target_os = "uefi")]
    pub(crate) fn as_bytes(&self) -> &'a [u8] {
        self.tree.as_bytes()
    }

    #[cfg(target_os = "uefi")]
    pub(crate) fn has_initrd_address(&self) -> bool {
        self.tree.as_fdt().all_nodes().any(|node| {
            node.name() == "chosen"
                && node
                    .properties()
                    .any(|prop| matches!(prop.name(), "linux,initrd-start" | "linux,initrd-end"))
        })
    }

    fn visit_reservations(
        &self,
        mut visit: impl FnMut(MemoryReservation) -> Result<(), ImageError>,
    ) -> Result<(), ImageError> {
        let mut result = Ok(());
        self.tree.for_each_reservation(|range| {
            if result.is_ok() {
                result = visit(range);
            }
        })?;
        result
    }

    /// Plans exact page allocations for an external tree's static reservations.
    /// Ranges outside the firmware map remain in the tree and are unavailable
    /// to the EFI allocator. Other overlaps must be protected or allocatable.
    pub(crate) fn plan_external(
        &self,
        map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
        classify: impl FnOnce(&mut MemoryMap) -> Result<(), ImageError>,
    ) -> Result<PageClaims, ImageError> {
        // Check the original policy of each tuple before combining ordinary
        // and no-map reservations. They do not admit the same backing types.
        self.visit_reservations(|reservation| validate_backing(reservation, map.clone(), true))?;
        let mut inventory = MemoryMap::new();
        classify(&mut inventory)?;
        let mut claims = PageClaims::new();
        plan_efi_reservations(&self.tree, &mut inventory, None, |pages| {
            // A merged span can cross EFI descriptor boundaries. Allocate
            // each intersection independently, even for adjacent descriptors.
            for entry in map.clone() {
                let entry = entry.borrow();
                if entry.ty != MemoryType::CONVENTIONAL {
                    continue;
                }
                let end = descriptor_end(entry).ok_or(NoMapError::InvalidRange)?;
                let claim = entry.phys_start.max(pages.start as u64)..end.min(pages.end as u64);
                if !claim.is_empty() {
                    claims.push(claim).map_err(|_| NoMapError::Capacity)?;
                }
            }
            Ok(())
        })
        .map_err(layout_error)?;
        claims.sort_unstable_by_key(|range| range.start);
        Ok(claims)
    }

    /// Checks that the firmware already protects every reservation in its tree.
    pub(crate) fn plan_firmware(
        &self,
        map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
        classify: impl FnOnce(&mut MemoryMap) -> Result<(), ImageError>,
    ) -> Result<(), ImageError> {
        self.visit_reservations(|reservation| {
            // A no-map exclusion needs no backing in holes outside the EFI
            // allocator. Unlike an upload, firmware must not leave free pages
            // in the exclusion. Ordinary reservations still need full coverage.
            if reservation.no_map {
                return validate_backing(reservation, map.clone(), false);
            }
            if !efi_memory_covers(map.clone(), reservation.address, reservation.size, |kind| {
                firmware_protects(reservation, kind)
            }) {
                return Err(ImageError::UnprotectedReservation(reservation));
            }
            Ok(())
        })?;
        let mut inventory = MemoryMap::new();
        classify(&mut inventory)?;
        self.check_layout(&mut inventory, None)
    }

    pub(crate) fn check_layout(
        &self,
        inventory: &mut MemoryMap,
        kernel: Option<Range<usize>>,
    ) -> Result<(), ImageError> {
        plan_efi_reservations(&self.tree, inventory, kernel, |_| Ok(())).map_err(layout_error)
    }
}

fn layout_error(error: NoMapError) -> ImageError {
    match error {
        NoMapError::Capacity => ImageError::OutOfResources,
        _ => ImageError::Layout(error),
    }
}

fn descriptor_end(entry: &MemoryDescriptor) -> Option<u64> {
    entry
        .phys_start
        .checked_add(entry.page_count.checked_mul(EFI_PAGE_SIZE)?)
}

fn validate_backing(
    reservation: MemoryReservation,
    map: impl Iterator<Item = impl Borrow<MemoryDescriptor>>,
    allow_free: bool,
) -> Result<(), ImageError> {
    let start = reservation.address & !(EFI_PAGE_SIZE - 1);
    let end = (reservation.address + reservation.size)
        .checked_next_multiple_of(EFI_PAGE_SIZE)
        .ok_or(ImageError::UnprotectedReservation(reservation))?;
    for entry in map {
        let entry = entry.borrow();
        let entry_end =
            descriptor_end(entry).ok_or(ImageError::UnprotectedReservation(reservation))?;
        let claim = start.max(entry.phys_start)..end.min(entry_end);
        if claim.is_empty() {
            continue;
        }
        // Runtime mappings must remain accessible even inside reserved memory.
        if entry.att.contains(MemoryAttribute::RUNTIME)
            || !entry.phys_start.is_multiple_of(EFI_PAGE_SIZE)
            || matches!(
                entry.ty,
                MemoryType::RUNTIME_SERVICES_CODE | MemoryType::RUNTIME_SERVICES_DATA
            )
        {
            return Err(ImageError::UnprotectedReservation(reservation));
        }
        if firmware_protects(reservation, entry.ty) {
            continue;
        }
        if !allow_free || entry.ty != MemoryType::CONVENTIONAL {
            return Err(ImageError::UnprotectedReservation(reservation));
        }
    }
    Ok(())
}

fn firmware_protects(reservation: MemoryReservation, kind: MemoryType) -> bool {
    if reservation.no_map {
        return kind == MemoryType::RESERVED;
    }
    // Boot Services Data can carry ordinary reservations. The receiving OS
    // preserves them from the FDT before reclaiming boot memory.
    matches!(
        kind,
        MemoryType::RESERVED
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::RUNTIME_SERVICES_CODE
            | MemoryType::RUNTIME_SERVICES_DATA
            | MemoryType::UNUSABLE
            | MemoryType::ACPI_RECLAIM
            | MemoryType::ACPI_NON_VOLATILE
    )
}

/// Proves complete physical coverage, including adjacent, unordered descriptors.
/// Overflowing descriptors cannot establish coverage. This checks backing only;
/// the caller still owns the pointer lifetime and chooses admissible EFI types.
pub(crate) fn efi_memory_covers(
    map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
    start: u64,
    length: u64,
    accepts: impl Fn(MemoryType) -> bool,
) -> bool {
    let Some(end) = start.checked_add(length) else {
        return false;
    };
    let mut cursor = start;
    while cursor < end {
        let next = map
            .clone()
            .filter_map(|entry| {
                let entry = entry.borrow();
                if !accepts(entry.ty) || entry.phys_start > cursor {
                    return None;
                }
                descriptor_end(entry)
            })
            .filter(|limit| *limit > cursor)
            .max();
        let Some(next) = next else { return false };
        cursor = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use fdt_edit::{Fdt, Node, Property};

    use super::*;

    #[test]
    fn accepts_both_timebase_widths_without_truncating_ticks() {
        for (value, frequency) in [
            (24_000_000u32.to_be_bytes().to_vec(), 24_000_000u64),
            (5_000_000_000u64.to_be_bytes().to_vec(), 5_000_000_000u64),
        ] {
            let mut fdt = Fdt::new();
            let cpus = fdt.add_node(fdt.root_id(), Node::new("cpus"));
            fdt.node_mut(cpus)
                .unwrap()
                .set_property(Property::new("timebase-frequency", value));
            let bytes = fdt.encode();
            let parsed = BootFdt::parse(bytes.as_ref()).unwrap();
            assert_eq!(parsed.timebase, frequency);
        }
    }

    #[test]
    fn only_the_loader_requires_a_nonzero_clock() {
        let mut fdt = Fdt::new();
        let cpus = fdt.add_node(fdt.root_id(), Node::new("cpus"));
        for value in [None, Some(vec![0; 4]), Some(vec![1; 5])] {
            if let Some(value) = value {
                fdt.node_mut(cpus)
                    .unwrap()
                    .set_property(Property::new("timebase-frequency", value));
            }
            let bytes = fdt.encode();
            assert!(ValidatedFdt::parse(bytes.as_ref()).is_ok());
            assert!(matches!(
                BootFdt::parse(bytes.as_ref()),
                Err(ImageError::Timebase)
            ));
        }
    }

    fn reservation_tree(reg: &[u32], no_map: bool) -> Vec<u8> {
        let mut fdt = Fdt::new();
        fdt.memory_reservations.push(fdt_edit::MemoryReservation {
            address: 0x9000_0000,
            size: 0x1000,
        });
        let root = fdt.root_id();
        let cpus = fdt.add_node(root, Node::new("cpus"));
        fdt.node_mut(cpus).unwrap().set_property(Property::new(
            "timebase-frequency",
            24_000_000u32.to_be_bytes().to_vec(),
        ));
        let parent = fdt.add_node(root, Node::new("reserved-memory"));
        for node in [root, parent] {
            for name in ["#address-cells", "#size-cells"] {
                fdt.node_mut(node)
                    .unwrap()
                    .set_property(Property::new(name, 1u32.to_be_bytes().to_vec()));
            }
        }
        fdt.node_mut(parent)
            .unwrap()
            .set_property(Property::new("ranges", vec![]));
        let id = fdt.add_node(parent, Node::new("buffer@91000000"));
        let node = fdt.node_mut(id).unwrap();
        node.set_property(Property::new(
            "reg",
            reg.iter().flat_map(|word| word.to_be_bytes()).collect(),
        ));
        if no_map {
            node.set_property(Property::new("no-map", vec![]));
        }
        fdt.encode().as_ref().to_vec()
    }

    #[test]
    fn external_reservations_claim_only_free_pages_and_preserve_exclusions() {
        // Two overlapping tuples share a page. The first also spans a hole
        // and a page already reserved by firmware.
        let bytes = reservation_tree(&[0x9100_0001, 0x3000, 0x9100_3800, 0x900], true);
        let tree = BootFdt::parse(&bytes).unwrap();
        let free = MemoryDescriptor {
            phys_start: 0x9100_3000,
            page_count: 3,
            ty: MemoryType::CONVENTIONAL,
            ..MemoryDescriptor::default()
        };
        let mut map = [
            free,
            MemoryDescriptor {
                phys_start: 0x9100_1000,
                page_count: 1,
                ty: MemoryType::RESERVED,
                ..free
            },
            MemoryDescriptor {
                phys_start: 0x9100_0000,
                page_count: 1,
                ..free
            },
            MemoryDescriptor {
                phys_start: 0x9000_0000,
                page_count: 1,
                ty: MemoryType::RESERVED,
                ..free
            },
        ];
        assert!(tree.validate_uefi_reservations(map.iter()).is_err());
        assert_eq!(
            tree.external_reservation_pages(map.iter()).unwrap(),
            [0x9100_0000..0x9100_1000, 0x9100_3000..0x9100_5000]
        );
        for conflict in [
            MemoryDescriptor {
                ty: MemoryType::LOADER_DATA,
                ..free
            },
            MemoryDescriptor {
                ty: MemoryType::RESERVED,
                att: MemoryAttribute::RUNTIME,
                ..free
            },
            MemoryDescriptor {
                page_count: u64::MAX,
                ..free
            },
        ] {
            map[0] = conflict;
            assert!(matches!(
                tree.external_reservation_pages(map.iter()),
                Err(ImageError::UnprotectedReservation(_))
            ));
        }
    }

    #[test]
    fn external_claim_capacity_counts_disjoint_pages_after_merging() {
        let free = MemoryDescriptor {
            phys_start: 0x9100_0000,
            page_count: (MAX_PAGE_CLAIMS as u64 + 1) * 2,
            ty: MemoryType::CONVENTIONAL,
            ..MemoryDescriptor::default()
        };
        let mut reg = Vec::new();
        for index in 0..MAX_PAGE_CLAIMS as u32 {
            reg.extend([0x9100_0000 + index * 0x2000, 0x1000]);
        }
        let plan = |reg: &[u32]| {
            let bytes = reservation_tree(reg, false);
            BootFdt::parse(&bytes)
                .unwrap()
                .external_reservation_pages([free].into_iter())
        };
        // The first failure must reflect the final union, not a full prefix.
        let extra = 0x9100_0000 + MAX_PAGE_CLAIMS as u32 * 0x2000;
        reg.extend([extra, 0x1000]);
        assert_eq!(plan(&reg), Err(ImageError::OutOfResources));
        let mut bridged = reg.clone();
        bridged.extend([0x9100_0000, extra - 0x9100_0000 + 0x1000]);
        let merged = plan(&bridged).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0], 0x9100_0000..u64::from(extra + 0x1000));
        bridged.rotate_right(2);
        assert_eq!(plan(&bridged).unwrap(), merged);
        // Adjacent EFI descriptors are separate allocations even when the
        // receiver coalesces all of them into a single memory region.
        let bytes = reservation_tree(&bridged, false);
        let tree = BootFdt::parse(&bytes).unwrap();
        let descriptors = (0..=MAX_PAGE_CLAIMS).map(|index| MemoryDescriptor {
            phys_start: free.phys_start + index as u64 * EFI_PAGE_SIZE,
            page_count: 1,
            ..free
        });
        let claims = tree
            .external_reservation_pages(descriptors.clone().take(MAX_PAGE_CLAIMS))
            .unwrap();
        assert_eq!(claims.len(), MAX_PAGE_CLAIMS);
        assert_eq!(claims[0], 0x9100_0000..0x9100_1000);
        assert_eq!(
            tree.external_reservation_pages(descriptors),
            Err(ImageError::OutOfResources)
        );
    }

    fn inventory(
        out: &mut MemoryMap,
        entries: impl Iterator<Item = impl Borrow<MemoryDescriptor>>,
        vendor: usize,
    ) -> Result<(), ImageError> {
        use core::ptr::NonNull;

        use uefi_raw::table::system::SystemTable;
        let mut system = SystemTable {
            firmware_vendor: vendor as _,
            ..SystemTable::default()
        };

        let entries = entries.map(|d| *d.borrow()).collect::<Vec<_>>();
        if entries.iter().any(|d| descriptor_end(d).is_none()) {
            return Err(ImageError::Layout(NoMapError::InvalidRange));
        }
        // SAFETY: synthetic descriptors have checked bounds, no MAT or config
        // entries, and only the address of the vendor string is inspected.
        unsafe {
            let tables = efi_boot::FirmwareTables::from_raw(NonNull::from(&mut system));
            someboot::no_map::efi::project_inventory(out, &tables, entries.into_iter(), None)
                .map_err(|status| match status {
                    uefi_raw::Status::OUT_OF_RESOURCES => ImageError::OutOfResources,
                    other => ImageError::Inventory(other),
                })?;
        }
        Ok(())
    }

    impl BootFdt<'_> {
        fn external_reservation_pages(
            &self,
            map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
        ) -> Result<PageClaims, ImageError> {
            self.plan_external(map.clone(), |out| inventory(out, map, 0))
        }
        fn validate_uefi_reservations(
            &self,
            map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
        ) -> Result<(), ImageError> {
            self.plan_firmware(map.clone(), |out| inventory(out, map, 0))
        }
    }

    fn project(
        tree: &BootFdt<'_>,
        entry: MemoryDescriptor,
        vendor: usize,
        kernel: Option<Range<usize>>,
    ) -> Result<(), ImageError> {
        let mut map = MemoryMap::new();
        inventory(&mut map, [entry].into_iter(), vendor)?;
        tree.check_layout(&mut map, kernel)
    }

    #[test]
    fn loaded_kernel_must_fit_the_remaining_inventory_slots() {
        let free = MemoryDescriptor {
            phys_start: 0x9100_0000,
            page_count: 1024,
            ty: MemoryType::CONVENTIONAL,
            ..MemoryDescriptor::default()
        };
        let reg: Vec<_> = (0..255)
            .flat_map(|i| [0x9100_1000 + i * 0x2000, 0x1000])
            .collect();
        let bytes = reservation_tree(&reg, false);
        let tree = BootFdt::parse(&bytes).unwrap();
        // 511 entries before loading, 512 at the edge, 513 in the middle.
        assert_eq!(project(&tree, free, 0, None), Ok(()));
        assert_eq!(
            project(&tree, free, 0, Some(0x913f_0000..0x9140_0000)),
            Ok(())
        );
        assert_eq!(
            project(&tree, free, 0, Some(0x9130_0000..0x9131_0000)),
            Err(ImageError::OutOfResources)
        );
    }

    #[test]
    fn kernel_below_last_exclusion_still_counts_toward_capacity() {
        let free = MemoryDescriptor {
            phys_start: 0x9100_0000,
            page_count: 1024,
            ty: MemoryType::CONVENTIONAL,
            ..MemoryDescriptor::default()
        };
        let bytes = reservation_tree(&[0x913f_f000, 0x1000], true);
        let mut fdt = Fdt::from_bytes(&bytes).unwrap();
        for i in 0..255 {
            fdt.memory_reservations.push(fdt_edit::MemoryReservation {
                address: 0x9100_0000 + i * 0x2000,
                size: 0x1000,
            });
        }
        let bytes = fdt.encode();
        let tree = BootFdt::parse(bytes.as_ref()).unwrap();
        // 256 reserved ranges interleaved with 255 gaps. The last range
        // stays excluded even when a lower gap is split by the kernel.
        assert_eq!(project(&tree, free, 0, None), Ok(()));
        assert_eq!(
            project(&tree, free, 0, Some(0x9130_0000..0x9131_0000)),
            Err(ImageError::OutOfResources)
        );
    }

    #[test]
    fn inventory_keeps_uncached_runtime_ram_distinct_from_write_back() {
        let runtime = MemoryDescriptor {
            ty: MemoryType::RUNTIME_SERVICES_DATA,
            phys_start: 0x9100_0000,
            page_count: 1,
            att: MemoryAttribute::RUNTIME | MemoryAttribute::UNCACHEABLE,
            ..MemoryDescriptor::default()
        };
        let wb = MemoryDescriptor {
            phys_start: 0x9100_1000,
            att: MemoryAttribute::RUNTIME | MemoryAttribute::WRITE_BACK,
            ..runtime
        };
        let mut map = MemoryMap::new();
        inventory(&mut map, [runtime, wb].into_iter(), 0).unwrap();
        assert_eq!(map.len(), 2);
        assert_ne!(map[0].mapping, map[1].mapping);
    }

    #[test]
    fn retained_boot_services_storage_does_not_fragment_as_free_ram() {
        let data = MemoryDescriptor {
            phys_start: 0x9100_0000,
            page_count: 522,
            ty: MemoryType::BOOT_SERVICES_DATA,
            ..MemoryDescriptor::default()
        };
        let reg: Vec<_> = (0..261)
            .flat_map(|i| [0x9100_0000 + i * 0x2000, 0x1000])
            .collect();
        let bytes = reservation_tree(&reg, false);
        let tree = BootFdt::parse(&bytes).unwrap();
        assert_eq!(
            project(&tree, data, 0, None),
            Err(ImageError::OutOfResources)
        );
        assert_eq!(project(&tree, data, 0x9100_1000, None), Ok(()));
    }

    #[test]
    fn static_reservations_must_fit_the_receiver_inventory() {
        let free = MemoryDescriptor {
            phys_start: 0x9100_0000,
            page_count: 522,
            ty: MemoryType::CONVENTIONAL,
            ..MemoryDescriptor::default()
        };
        let reg: Vec<_> = (0..261)
            .flat_map(|i| [0x9100_0000 + i * 0x2000, 0x1000])
            .collect();
        let bytes = reservation_tree(&reg, false);
        let tree = BootFdt::parse(&bytes).unwrap();
        assert_eq!(
            tree.external_reservation_pages([free].into_iter()),
            Err(ImageError::OutOfResources)
        );
    }

    #[test]
    fn firmware_exclusion_limit_includes_protected_pages() {
        let map = [MemoryDescriptor {
            phys_start: 0x9000_0000,
            page_count: 0x2000,
            ty: MemoryType::RESERVED,
            ..MemoryDescriptor::default()
        }];
        let mut reg: Vec<_> = (0..129)
            .flat_map(|i| [0x9100_0000 + i * 0x2000, 0x1000])
            .collect();
        let validate = |reg: &[u32]| {
            let bytes = reservation_tree(reg, true);
            BootFdt::parse(&bytes)
                .unwrap()
                .validate_uefi_reservations(map.iter())
        };
        assert_eq!(validate(&reg), Err(ImageError::OutOfResources));
        reg.extend([0x9100_1000, 0x1000]);
        assert_eq!(validate(&reg), Ok(()));
    }

    #[test]
    fn firmware_reservations_distinguish_exclusions_from_backed_storage() {
        let valid = reservation_tree(&[0x9100_0000, 0x2000], false);
        let parsed = BootFdt::parse(&valid).unwrap();
        let descriptor = |start, pages, ty| MemoryDescriptor {
            phys_start: start,
            page_count: pages,
            ty,
            ..MemoryDescriptor::default()
        };
        let mut map = [
            descriptor(0x9100_1000, 1, MemoryType::BOOT_SERVICES_DATA),
            descriptor(0x9000_0000, 1, MemoryType::RESERVED),
            descriptor(0x9100_0000, 1, MemoryType::BOOT_SERVICES_DATA),
        ];
        assert_eq!(parsed.validate_uefi_reservations(map.iter()), Ok(()));
        let no_map_bytes = reservation_tree(&[0x9100_0000, 0x2000], true);
        let no_map = BootFdt::parse(&no_map_bytes).unwrap();
        assert!(matches!(
            no_map.validate_uefi_reservations(map.iter()),
            Err(ImageError::UnprotectedReservation(MemoryReservation {
                no_map: true,
                ..
            }))
        ));
        map[0].ty = MemoryType::RESERVED;
        map[2].ty = MemoryType::RESERVED;
        assert_eq!(no_map.validate_uefi_reservations(map.iter()), Ok(()));
        // A no-map exclusion can describe a device range outside the EFI map.
        assert_eq!(no_map.validate_uefi_reservations(map[1..2].iter()), Ok(()));
        assert_eq!(no_map.validate_uefi_reservations(map[1..].iter()), Ok(()));
        map[2].ty = MemoryType::CONVENTIONAL;
        assert!(no_map.validate_uefi_reservations(map[1..].iter()).is_err());
        map[2].ty = MemoryType::RESERVED;
        map[2].att = MemoryAttribute::RUNTIME;
        assert!(no_map.validate_uefi_reservations(map.iter()).is_err());
        map[2].att = MemoryAttribute::empty();
        // A gap, allocatable RAM or overflowing descriptor cannot protect the
        // entire reservation, even when its first byte is covered.
        map[0].phys_start += 0x1000;
        assert!(parsed.validate_uefi_reservations(map.iter()).is_err());
        map[0].phys_start -= 0x1000;
        for kind in [
            MemoryType::CONVENTIONAL,
            MemoryType::LOADER_DATA,
            MemoryType::BOOT_SERVICES_CODE,
        ] {
            map[0].ty = kind;
            assert!(parsed.validate_uefi_reservations(map.iter()).is_err());
        }
        map[0].ty = MemoryType::RESERVED;
        map[0].page_count = u64::MAX;
        assert!(parsed.validate_uefi_reservations(map.iter()).is_err());
    }
}
