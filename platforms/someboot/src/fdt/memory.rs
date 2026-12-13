use core::ops::Range;

use heapless::Vec;

use crate::{
    boot_payload::InitramfsRange,
    consts::PAGE_SIZE,
    fdt::fdt_base,
    mem::{MemoryDescriptor, MemoryType, add_memory_descriptor},
};

fn decode_address(bytes: &[u8]) -> Option<usize> {
    let value = match bytes.len() {
        4 => u32::from_be_bytes(bytes.try_into().ok()?) as u64,
        8 => u64::from_be_bytes(bytes.try_into().ok()?),
        _ => return None,
    };
    usize::try_from(value).ok()
}

fn initramfs_from_fdt(fdt: fdt_raw::Fdt<'_>) -> Option<Result<InitramfsRange, &'static str>> {
    let chosen = fdt.chosen()?;
    let start = chosen.find_property("linux,initrd-start");
    let end = chosen.find_property("linux,initrd-end");
    if start.is_none() && end.is_none() {
        return None;
    }
    Some((|| {
        let start = decode_address(start.ok_or("missing linux,initrd-start")?.as_slice())
            .ok_or("invalid linux,initrd-start")?;
        let end = decode_address(end.ok_or("missing linux,initrd-end")?.as_slice())
            .ok_or("invalid linux,initrd-end")?;
        let start = normalize_fdt_address(start);
        let end = normalize_fdt_address(end);
        if start >= end {
            return Err("empty or reversed initramfs range");
        }
        let reservation_start = start & !(PAGE_SIZE - 1);
        let reservation_end = end
            .checked_next_multiple_of(PAGE_SIZE)
            .ok_or("initramfs reservation alignment overflows")?;
        let contained = fdt.memory().any(|memory| {
            memory.regions().any(|region| {
                normalize_region(region.address, region.size)
                    .is_some_and(|ram| ram.start <= reservation_start && reservation_end <= ram.end)
            })
        });
        if !contained {
            return Err("initramfs reservation is outside usable RAM");
        }
        Ok(InitramfsRange {
            start,
            end,
            reclaimable: false,
        })
    })())
}

fn reserved_node_ranges<'a>(fdt: &fdt_raw::Fdt<'a>) -> impl Iterator<Item = Range<usize>> + 'a {
    fdt.reserved_memory()
        .flat_map(|node| node.reg().into_iter().flatten())
        .filter_map(|reg| normalize_region(reg.address, reg.size?))
}

/// Check the live blob and original reservations at byte granularity.
pub(crate) fn console_shares_reserved_page(
    fdt: &fdt_raw::Fdt<'_>,
    blob_start: usize,
    pages: &Range<usize>,
) -> bool {
    // The firmware blob is still live until save_fdt() copies it into boot RAM.
    // Firmware need not list the blob itself in its reservation table.
    let blob = blob_start..blob_start.saturating_add(fdt.header().totalsize as usize);
    crate::mem::overlaps(pages, &blob)
        || fdt
            .memory_reservations()
            .filter_map(|reg| normalize_region(reg.address, reg.size))
            .chain(reserved_node_ranges(fdt))
            .any(|range| crate::mem::overlaps(pages, &range))
}

pub(crate) fn console_overlaps_ram(fdt: &fdt_raw::Fdt<'_>, pages: &Range<usize>) -> bool {
    fdt.memory().any(|memory| {
        memory.regions().any(|region| {
            normalize_region(region.address, region.size)
                .is_some_and(|ram| crate::mem::overlaps(pages, &ram))
        })
    })
}

pub fn init_memory_map() -> Option<()> {
    let fdt = super::fdt_base()?;

    #[cfg(efi)]
    let add_fdt_ram = !crate::efi_stub::is_uefi_available();
    #[cfg(not(efi))]
    let add_fdt_ram = true;
    if add_fdt_ram {
        for memory in fdt.memory() {
            for region in memory.regions() {
                let Some(region) = normalize_region(region.address, region.size) else {
                    continue;
                };

                add_memory_descriptor(MemoryDescriptor {
                    physical_start: region.start,
                    size_in_bytes: region.end - region.start,
                    memory_type: MemoryType::Free,
                })
                .unwrap();
            }
        }
    }

    for reserved in fdt.memory_reservations() {
        let Some(region) = normalize_region(reserved.address, reserved.size) else {
            continue;
        };
        add_memory_descriptor(MemoryDescriptor::new_aligned(
            region.start,
            region.end - region.start,
            MemoryType::Reserved,
            PAGE_SIZE,
        ))
        .unwrap();
    }

    for region in reserved_node_ranges(&fdt) {
        add_memory_descriptor(MemoryDescriptor::new_with_range(
            region,
            MemoryType::Reserved,
        ))
        .unwrap();
    }

    if let Some(range) = initramfs_from_fdt(fdt)
        && crate::boot_payload::boot_range().is_none()
    {
        let range = range.unwrap_or_else(|error| panic!("invalid host initramfs: {error}"));
        let reservation = MemoryDescriptor::new_aligned(
            range.start,
            range.end - range.start,
            MemoryType::Reserved,
            PAGE_SIZE,
        );
        let reclaimable = archive_reservation_was_free(crate::mem::memory_map(), &reservation);
        if let Some(pages) = range.interior_pages().filter(|_| reclaimable) {
            // Only complete, exclusively reserved pages can later be exported
            // as Free. Shared boundary pages stay firmware-reserved across boots.
            let start = pages.start as usize;
            let end = pages.end().unwrap() as usize;
            let limit = reservation.physical_start + reservation.size_in_bytes;
            for (span, kind) in [
                (reservation.physical_start..start, MemoryType::Reserved),
                (start..end, MemoryType::BootData),
                (end..limit, MemoryType::Reserved),
            ] {
                if !span.is_empty() {
                    add_memory_descriptor(MemoryDescriptor::new_with_range(span, kind))
                        .expect("failed to reserve host initramfs pages");
                }
            }
        } else if let Err(error) = add_memory_descriptor(reservation.clone()) {
            let already_reserved = crate::mem::memory_map().iter().any(|entry| {
                entry.memory_type == MemoryType::Reserved
                    && entry.physical_start <= reservation.physical_start
                    && entry
                        .physical_start
                        .checked_add(entry.size_in_bytes)
                        .is_some_and(|end| {
                            end >= reservation.physical_start + reservation.size_in_bytes
                        })
            });
            assert!(
                already_reserved,
                "failed to reserve host initramfs: {error:?}"
            );
        }
        crate::boot_payload::publish(range.start, range.end, reclaimable);
    }

    Some(())
}

fn archive_reservation_was_free(
    memory_map: &[MemoryDescriptor],
    reservation: &MemoryDescriptor,
) -> bool {
    let start = reservation.physical_start;
    let Some(end) = start.checked_add(reservation.size_in_bytes) else {
        return false;
    };
    let mut covered = false;
    for entry in memory_map {
        let Some(limit) = entry.physical_start.checked_add(entry.size_in_bytes) else {
            return false;
        };
        if entry.physical_start < end && start < limit {
            if covered
                || entry.memory_type != MemoryType::Free
                || entry.physical_start > start
                || limit < end
            {
                return false;
            }
            covered = true;
        }
    }
    covered
}

pub fn memories() -> impl Iterator<Item = Range<usize>> {
    let mut res = Vec::<_, 128>::new();
    if let Some(fdt) = fdt_base() {
        for memory in fdt.memory() {
            for region in memory.regions() {
                if let Some(region) = normalize_region(region.address, region.size) {
                    res.push(region).ok();
                }
            }
        }
    }
    res.into_iter()
}

fn normalize_region(address: u64, size: u64) -> Option<Range<usize>> {
    if size == 0 {
        return None;
    }

    let start = normalize_fdt_address(address as usize);
    let size = size as usize;
    let end = start.checked_add(size)?;
    Some(start..end)
}

fn normalize_fdt_address(address: usize) -> usize {
    <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_node_keeps_each_reg_tuple_at_byte_granularity() {
        use fdt_edit::{Fdt, Node, Property};

        let mut tree = Fdt::new();
        let reserved = tree.add_node(tree.root_id(), Node::new("reserved-memory"));
        let cells = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect();
        let bus = tree.node_mut(reserved).unwrap();
        bus.set_property(Property::new("#address-cells", cells(&[1])));
        bus.set_property(Property::new("#size-cells", cells(&[1])));
        let device = tree.add_node(reserved, Node::new("firmware@1000"));
        tree.node_mut(device).unwrap().set_property(Property::new(
            "reg",
            cells(&[0x1000, 0x80, 0x8800_0010, 0x100]),
        ));

        let blob = tree.encode();
        let fdt = fdt_raw::Fdt::from_bytes(blob.as_ref()).unwrap();
        assert!(reserved_node_ranges(&fdt).eq([0x1000..0x1080, 0x8800_0010..0x8800_0110]));
        assert!(console_shares_reserved_page(
            &fdt,
            0x9000,
            &(0x1000..0x2000)
        ));
        assert!(console_shares_reserved_page(
            &fdt,
            0x9000,
            &(0x8800_0000..0x8800_1000)
        ));
        assert!(console_shares_reserved_page(
            &fdt,
            0x9ff0,
            &(0xa000..0xb000)
        ));
        assert!(!console_shares_reserved_page(
            &fdt,
            0x9000,
            &(0x2000..0x3000)
        ));
    }

    #[test]
    fn preexisting_reservation_is_not_owned_by_the_archive() {
        let archive =
            MemoryDescriptor::new_aligned(0x2000, 0x1000, MemoryType::Reserved, PAGE_SIZE);
        let free = MemoryDescriptor {
            physical_start: 0x1000,
            size_in_bytes: 0x3000,
            memory_type: MemoryType::Free,
        };
        let reserved = MemoryDescriptor {
            memory_type: MemoryType::Reserved,
            ..free.clone()
        };
        assert!(!archive_reservation_was_free(
            &[free.clone(), archive.clone()],
            &archive
        ));
        assert!(!archive_reservation_was_free(
            &[free.clone(), free.clone()],
            &archive
        ));
        assert!(archive_reservation_was_free(&[free], &archive));
        assert!(!archive_reservation_was_free(&[reserved], &archive));
        assert!(!archive_reservation_was_free(
            &[
                MemoryDescriptor {
                    physical_start: 0x1000,
                    size_in_bytes: 0x1000,
                    memory_type: MemoryType::Free,
                },
                archive.clone(),
                MemoryDescriptor {
                    physical_start: 0x3000,
                    size_in_bytes: 0x1000,
                    memory_type: MemoryType::Free,
                },
            ],
            &archive
        ));
    }
}
