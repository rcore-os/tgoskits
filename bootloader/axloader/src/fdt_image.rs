//! RISC-V UEFI clock and page ownership policy for a validated device tree.

use core::{borrow::Borrow, ops::Range};

use fdt_validation::{MemoryReservation, ValidatedFdt};
use thiserror::Error;
use uefi_raw::table::boot::{MemoryAttribute, MemoryDescriptor, MemoryType};

const EFI_PAGE_SIZE: u64 = uefi_raw::table::boot::PAGE_SIZE as u64;
/// Bound outstanding EFI allocations to the receiver's input map capacity.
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
        let fdt = tree.as_fdt();
        let mut cpus = fdt
            .find_children_by_path("/")
            .filter(|node| node.name() == "cpus");
        let cpu = cpus.next().ok_or(ImageError::Timebase)?;
        let mut clocks = cpu
            .properties()
            .filter(|prop| prop.name() == "timebase-frequency");
        let clock = clocks.next().ok_or(ImageError::Timebase)?;
        let timebase = match clock.len() {
            4 => clock.as_u32().map(u64::from),
            8 => clock.as_u64(),
            _ => None,
        }
        .filter(|hz| *hz != 0)
        .ok_or(ImageError::Timebase)?;
        if cpus.next().is_some() || clocks.next().is_some() {
            return Err(ImageError::Timebase);
        }
        Ok(Self { tree, timebase })
    }

    pub(crate) fn as_bytes(&self) -> &'a [u8] {
        self.tree.as_bytes()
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
    pub(crate) fn external_reservation_pages(
        &self,
        map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
    ) -> Result<PageClaims, ImageError> {
        let mut claims = PageClaims::new();
        self.visit_reservations(|reservation| {
            visit_reservation_pages(reservation, map.clone(), |range| {
                merge_claim(&mut claims, range)
            })
        })?;
        Ok(claims)
    }

    /// Checks that the firmware already protects every reservation in its tree.
    pub(crate) fn validate_uefi_reservations(
        &self,
        map: impl Iterator<Item = impl Borrow<MemoryDescriptor>> + Clone,
    ) -> Result<(), ImageError> {
        self.visit_reservations(|reservation| {
            // A no-map exclusion needs no backing in holes outside the EFI
            // allocator. Unlike an upload, firmware must not leave free pages
            // in the exclusion. Ordinary reservations still need full coverage.
            if reservation.no_map {
                return visit_reservation_pages(reservation, map.clone(), |_| {
                    Err(ImageError::UnprotectedReservation(reservation))
                });
            }
            if !efi_memory_covers(map.clone(), reservation.address, reservation.size, |kind| {
                firmware_protects(reservation, kind)
            }) {
                return Err(ImageError::UnprotectedReservation(reservation));
            }
            Ok(())
        })?;
        Ok(())
    }
}

fn visit_reservation_pages(
    reservation: MemoryReservation,
    map: impl Iterator<Item = impl Borrow<MemoryDescriptor>>,
    mut claim_free: impl FnMut(Range<u64>) -> Result<(), ImageError>,
) -> Result<(), ImageError> {
    let start = reservation.address & !(EFI_PAGE_SIZE - 1);
    let end = (reservation.address + reservation.size)
        .checked_next_multiple_of(EFI_PAGE_SIZE)
        .ok_or(ImageError::UnprotectedReservation(reservation))?;
    for entry in map {
        let entry = entry.borrow();
        let entry_end = entry
            .page_count
            .checked_mul(EFI_PAGE_SIZE)
            .and_then(|size| entry.phys_start.checked_add(size))
            .ok_or(ImageError::UnprotectedReservation(reservation))?;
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
        if entry.ty != MemoryType::CONVENTIONAL {
            return Err(ImageError::UnprotectedReservation(reservation));
        }
        claim_free(claim)?;
    }
    Ok(())
}

// Keep adjacent descriptors separate for AllocateAddress. Merge overlaps
// before consuming capacity, including tuples that bridge several ranges.
fn merge_claim(claims: &mut PageClaims, mut claim: Range<u64>) -> Result<(), ImageError> {
    let index = claims.partition_point(|existing| existing.end <= claim.start);
    while index < claims.len() && claims[index].start < claim.end {
        let existing = claims.remove(index);
        claim.start = claim.start.min(existing.start);
        claim.end = claim.end.max(existing.end);
    }
    claims
        .insert(index, claim)
        .map_err(|_| ImageError::OutOfResources)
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
                entry
                    .page_count
                    .checked_mul(EFI_PAGE_SIZE)
                    .and_then(|size| entry.phys_start.checked_add(size))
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
        // A final tuple bridging two claims still fits even at capacity.
        let extra = 0x9100_0000 + MAX_PAGE_CLAIMS as u32 * 0x2000;
        reg.extend([extra, 0x1000]);
        assert_eq!(plan(&reg), Err(ImageError::OutOfResources));
        let last = reg.len() - 2;
        reg[last..].copy_from_slice(&[0x9100_0800, 0x2000]);
        let claims = plan(&reg).unwrap();
        assert_eq!(claims.len(), MAX_PAGE_CLAIMS - 1);
        assert_eq!(claims[0], 0x9100_0000..0x9100_3000);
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
