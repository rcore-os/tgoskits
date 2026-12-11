use core::ops::Range;

use heapless::Vec;
use num_align::NumAlign;
use ranges_ext::RangeOp;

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

/// One `/reserved-memory` child range with the boot-map kind it claims.
type ReservedRegion = (Range<usize>, MemoryType);

/// Mirrors the device-tree `status` binding: only `okay` and `ok` enable a node.
fn node_is_enabled(node: &fdt_raw::Node<'_>) -> bool {
    matches!(
        node.find_property_str("status"),
        None | Some("okay") | Some("ok")
    )
}

/// Classifies one `/reserved-memory` child before its ranges are recorded.
///
/// `no-map` and `reusable` describe opposite lifetimes for the same bytes, so a
/// node that sets both is rejected instead of silently preferring one. Only an
/// enabled node turns `no-map` into unmapped firmware state; a disabled node
/// keeps the ordinary reservation its `reg` property describes.
fn reserved_node_kind(node: &fdt_raw::Node<'_>) -> Result<MemoryType, &'static str> {
    let no_map = node.find_property("no-map").is_some();
    let reusable = node.find_property("reusable").is_some();
    if no_map && reusable {
        return Err("reserved-memory node sets both no-map and reusable");
    }
    if no_map && node_is_enabled(node) {
        return Ok(MemoryType::ReservedNoMap);
    }
    Ok(MemoryType::Reserved)
}

/// Resolves one `reg` tuple for the kind that claims it.
///
/// An ordinary reservation keeps the historical behavior of ignoring tuples it
/// cannot use. A firmware `no-map` claim is stricter: it must cover whole pages
/// and it cannot be dropped, because dropping it would make the bytes usable
/// again.
fn reserved_node_range(
    reg: fdt_raw::RegInfo,
    kind: MemoryType,
) -> Result<Option<Range<usize>>, &'static str> {
    let Some(size) = reg.size else {
        return match kind {
            MemoryType::ReservedNoMap => Err("firmware no-map reservation has no size"),
            _ => Ok(None),
        };
    };
    if size == 0 {
        return match kind {
            MemoryType::ReservedNoMap => Err("firmware no-map reservation is empty"),
            _ => Ok(None),
        };
    }
    let Some(range) = normalize_region(reg.address, size) else {
        return match kind {
            MemoryType::ReservedNoMap => Err("firmware no-map reservation is out of range"),
            _ => Ok(None),
        };
    };
    if kind != MemoryType::ReservedNoMap {
        return Ok(Some(range));
    }
    page_aligned_cover(range)
        .map(Some)
        .ok_or("firmware no-map reservation cannot be page-aligned")
}

/// Outward page cover of a firmware range, refusing arithmetic overflow.
///
/// Mapping granularity is a page, so a partially covered page would stay
/// mapped. Extending the claim to whole pages keeps the region unreachable at
/// the cost of at most one page on each side.
fn page_aligned_cover(range: Range<usize>) -> Option<Range<usize>> {
    let start = range.start.align_down(PAGE_SIZE);
    let end = range.end.checked_next_multiple_of(PAGE_SIZE)?;
    Some(start..end)
}

/// Normalized reservations from every `/reserved-memory` child.
///
/// Errors carry the offending node name so a boot failure names the firmware
/// declaration that could not be honored.
fn reserved_node_regions<'a>(
    fdt: &fdt_raw::Fdt<'a>,
) -> impl Iterator<Item = Result<ReservedRegion, (&'a str, &'static str)>> + 'a {
    let shape = reserved_reg_shape(fdt);
    fdt.reserved_memory()
        .flat_map(move |node| NodeRegions::new(&node, shape.as_ref()))
}

/// Shape of the `reg` property that children of `/reserved-memory` inherit.
///
/// `fdt_raw` ends a `reg` iterator without a diagnostic when a tuple cannot be
/// read, so an enabled `no-map` claim can only be honored where the `reg` tuple
/// width is known: a direct, static child of the root `/reserved-memory` bus
/// with 1..=2 address cells and 1..=2 size cells. Any other layout is refused
/// instead of being parsed best-effort.
struct ReservedRegShape {
    child_level: usize,
    tuple_bytes: usize,
}

fn reserved_reg_shape(fdt: &fdt_raw::Fdt<'_>) -> Option<ReservedRegShape> {
    let bus = fdt.find_by_path("/reserved-memory")?;
    // The same cell range `fdt_raw::RegIter` can parse.
    if !(1..=2).contains(&bus.address_cells) || !(1..=2).contains(&bus.size_cells) {
        return None;
    }
    Some(ReservedRegShape {
        child_level: bus.level() + 1,
        tuple_bytes: 4 * usize::from(bus.address_cells + bus.size_cells),
    })
}

/// Why an enabled `no-map` child has no static range this stage can honor.
///
/// A `no-map` claim that cannot be located must not survive as ordinary RAM, so
/// every case here refuses the boot instead of skipping the node.
fn no_map_reg_error(
    node: &fdt_raw::Node<'_>,
    shape: Option<&ReservedRegShape>,
) -> Option<&'static str> {
    let Some(shape) = shape.filter(|shape| shape.child_level == node.level()) else {
        return Some(
            "unsupported no-map layout: only static children of the root /reserved-memory bus are \
             honored",
        );
    };
    let Some(property) = node.find_property("reg") else {
        return Some(if node.find_property("size").is_some() {
            // The `size` binding leaves the address to a runtime allocator that
            // this boot stage does not implement.
            "dynamic no-map reservations are unsupported"
        } else {
            "firmware no-map reservation has no reg property"
        });
    };
    let bytes = property.as_slice().len();
    (bytes == 0 || !bytes.is_multiple_of(shape.tuple_bytes))
        .then_some("firmware no-map reservation has a malformed reg property")
}

/// Range stream of one `/reserved-memory` child.
///
/// An enabled `no-map` claim either yields at least one complete, non-empty
/// range or one error naming the node; it can never contribute nothing. Plain
/// reservations and disabled nodes keep the historical skip-unusable behavior.
struct NodeRegions<'a> {
    name: &'a str,
    kind: MemoryType,
    regs: Option<fdt_raw::RegIter<'a>>,
    pending_error: Option<&'static str>,
    produced: usize,
    finished: bool,
}

impl<'a> NodeRegions<'a> {
    fn new(node: &fdt_raw::Node<'a>, shape: Option<&ReservedRegShape>) -> Self {
        let mut ranges = Self {
            name: node.name(),
            kind: MemoryType::Reserved,
            regs: node.reg(),
            pending_error: None,
            produced: 0,
            finished: false,
        };
        // Property conflicts are reported before anything else about the node.
        match reserved_node_kind(node) {
            Ok(kind) => ranges.kind = kind,
            Err(error) => {
                ranges.pending_error = Some(error);
                return ranges;
            }
        }
        if ranges.kind == MemoryType::ReservedNoMap
            && let Some(error) = no_map_reg_error(node, shape)
        {
            ranges.pending_error = Some(error);
            ranges.regs = None;
        }
        ranges
    }
}

impl<'a> Iterator for NodeRegions<'a> {
    type Item = Result<ReservedRegion, (&'a str, &'static str)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        if let Some(error) = self.pending_error.take() {
            self.finished = true;
            return Some(Err((self.name, error)));
        }
        if let Some(regs) = self.regs.as_mut() {
            for reg in regs {
                match reserved_node_range(reg, self.kind) {
                    Ok(Some(range)) => {
                        self.produced += 1;
                        return Some(Ok((range, self.kind)));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.finished = true;
                        return Some(Err((self.name, error)));
                    }
                }
            }
        }
        self.finished = true;
        (self.kind == MemoryType::ReservedNoMap && self.produced == 0).then_some(Err((
            self.name,
            "firmware no-map reservation has no usable reg range",
        )))
    }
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
            .any(|range| crate::mem::overlaps(pages, &range))
        || reserved_node_regions(fdt)
            .filter_map(|region| region.ok())
            .any(|(range, _kind)| crate::mem::overlaps(pages, &range))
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

    for region in reserved_node_regions(&fdt) {
        let (range, memory_type) = region.unwrap_or_else(|(node, error)| {
            panic!("invalid /reserved-memory node {node}: {error}")
        });
        add_memory_descriptor(MemoryDescriptor::new_with_range(range.clone(), memory_type))
            .unwrap_or_else(|error| {
                panic!("failed to record /reserved-memory region {range:#x?}: {error:?}")
            });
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
        let no_map_conflict = crate::mem::memory_map().iter().any(|entry| {
            entry.memory_type == MemoryType::ReservedNoMap
                && crate::mem::overlaps(&entry.range(), &reservation.range())
        });
        assert!(
            !no_map_conflict,
            "host initramfs overlaps a firmware no-map region: {:#x?}",
            reservation.range()
        );
        match add_memory_descriptor(reservation.clone()) {
            Ok(()) => {}
            Err(error) => {
                let already_reserved = crate::mem::memory_map().iter().any(|entry| {
                    entry.memory_type == MemoryType::Reserved
                        && entry.physical_start <= reservation.physical_start
                        && entry.physical_start.saturating_add(entry.size_in_bytes)
                            >= reservation
                                .physical_start
                                .saturating_add(reservation.size_in_bytes)
                });
                assert!(
                    already_reserved,
                    "failed to reserve host initramfs: {error:?}"
                );
            }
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
    memory_map.iter().any(|entry| {
        entry.memory_type == MemoryType::Free
            && entry.physical_start <= start
            && entry
                .physical_start
                .checked_add(entry.size_in_bytes)
                .is_some_and(|free_end| end <= free_end)
    })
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
        assert!(reserved_node_regions(&fdt).eq([
            Ok((0x1000..0x1080, MemoryType::Reserved)),
            Ok((0x8800_0010..0x8800_0110, MemoryType::Reserved)),
        ]));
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
    fn no_map_is_honored_only_for_enabled_reserved_memory_nodes() {
        use fdt_edit::{Fdt, Node, Property};

        let cells = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect();
        let mut tree = Fdt::new();
        let reserved = tree.add_node(tree.root_id(), Node::new("reserved-memory"));
        let bus = tree.node_mut(reserved).unwrap();
        bus.set_property(Property::new("#address-cells", cells(&[1])));
        bus.set_property(Property::new("#size-cells", cells(&[1])));
        let secure = tree.add_node(reserved, Node::new("secure@100000"));
        let node = tree.node_mut(secure).unwrap();
        node.set_property(Property::new("reg", cells(&[0x10_0000, 0x1800])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));

        let firmware = tree.add_node(reserved, Node::new("firmware@200000"));
        let node = tree.node_mut(firmware).unwrap();
        node.set_property(Property::new("reg", cells(&[0x20_0000, 0x1000])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));
        node.set_property(Property::new("status", b"disabled\0".to_vec()));

        let cma = tree.add_node(reserved, Node::new("cma@300000"));
        let node = tree.node_mut(cma).unwrap();
        node.set_property(Property::new("reg", cells(&[0x30_0000, 0x1000])));
        node.set_property(Property::new("reusable", alloc::vec::Vec::new()));

        let contradictory = tree.add_node(reserved, Node::new("contradictory@400000"));
        let node = tree.node_mut(contradictory).unwrap();
        node.set_property(Property::new("reg", cells(&[0x40_0000, 0x1000])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));
        node.set_property(Property::new("reusable", alloc::vec::Vec::new()));
        let blob = tree.encode();
        let fdt = fdt_raw::Fdt::from_bytes(blob.as_ref()).unwrap();
        let regions: alloc::vec::Vec<_> = reserved_node_regions(&fdt).collect();

        assert_eq!(
            regions.as_slice(),
            &[
                // Whole pages are claimed outward, so no page stays half mapped.
                Ok((0x10_0000..0x10_2000, MemoryType::ReservedNoMap)),
                // A disabled node keeps the ordinary reservation of its `reg`.
                Ok((0x20_0000..0x20_1000, MemoryType::Reserved)),
                Ok((0x30_0000..0x30_1000, MemoryType::Reserved)),
                Err((
                    "contradictory@400000",
                    "reserved-memory node sets both no-map and reusable"
                )),
            ]
        );
    }

    #[test]
    fn enabled_no_map_claim_without_usable_reg_is_reported() {
        use fdt_edit::{Fdt, Node, Property};

        let cells = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect();
        let mut tree = Fdt::new();
        let reserved = tree.add_node(tree.root_id(), Node::new("reserved-memory"));
        let bus = tree.node_mut(reserved).unwrap();
        bus.set_property(Property::new("#address-cells", cells(&[1])));
        bus.set_property(Property::new("#size-cells", cells(&[1])));

        // A `no-map` claim without `reg` used to vanish: no item was produced,
        // so neither the claim nor its node name reached the boot map.
        let bare = tree.add_node(reserved, Node::new("bare@500000"));
        tree.node_mut(bare)
            .unwrap()
            .set_property(Property::new("no-map", alloc::vec::Vec::new()));

        // The `size` binding defers the address to a runtime allocator.
        let dynamic = tree.add_node(reserved, Node::new("dynamic@600000"));
        let node = tree.node_mut(dynamic).unwrap();
        node.set_property(Property::new("size", cells(&[0x1000])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));

        // Three bytes cannot even form one address cell.
        let truncated = tree.add_node(reserved, Node::new("truncated@700000"));
        let node = tree.node_mut(truncated).unwrap();
        node.set_property(Property::new(
            "reg",
            alloc::vec::Vec::from([0x00u8, 0x70, 0x00]),
        ));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));

        let empty = tree.add_node(reserved, Node::new("empty@800000"));
        let node = tree.node_mut(empty).unwrap();
        node.set_property(Property::new("reg", alloc::vec::Vec::new()));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));

        let zero = tree.add_node(reserved, Node::new("zero@900000"));
        let node = tree.node_mut(zero).unwrap();
        node.set_property(Property::new("reg", cells(&[0x90_0000, 0])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));

        // Historical behavior: a plain reservation without `reg` stays skipped.
        tree.add_node(reserved, Node::new("plain@a00000"));

        let blob = tree.encode();
        let fdt = fdt_raw::Fdt::from_bytes(blob.as_ref()).unwrap();
        let regions: alloc::vec::Vec<_> = reserved_node_regions(&fdt).collect();

        assert_eq!(
            regions.as_slice(),
            &[
                Err((
                    "bare@500000",
                    "firmware no-map reservation has no reg property"
                )),
                Err((
                    "dynamic@600000",
                    "dynamic no-map reservations are unsupported"
                )),
                Err((
                    "truncated@700000",
                    "firmware no-map reservation has a malformed reg property"
                )),
                Err((
                    "empty@800000",
                    "firmware no-map reservation has a malformed reg property"
                )),
                Err(("zero@900000", "firmware no-map reservation is empty")),
            ]
        );
    }

    #[test]
    fn enabled_no_map_outside_the_static_bus_layout_is_rejected() {
        use fdt_edit::{Fdt, Node, Property};

        let cells = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect();
        const LAYOUT: &str = "unsupported no-map layout: only static children of the root \
                              /reserved-memory bus are honored";

        // A `reg` tuple width that cannot be derived from a 1..=2 cell layout is
        // refused for `no-map`, while the plain reservation stays skipped.
        let mut wide = Fdt::new();
        let reserved = wide.add_node(wide.root_id(), Node::new("reserved-memory"));
        let bus = wide.node_mut(reserved).unwrap();
        bus.set_property(Property::new("#address-cells", cells(&[3])));
        bus.set_property(Property::new("#size-cells", cells(&[1])));
        let claim = wide.add_node(reserved, Node::new("wide@100000"));
        let node = wide.node_mut(claim).unwrap();
        node.set_property(Property::new("reg", cells(&[0, 0x10_0000, 0x1000])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));
        let plain = wide.add_node(reserved, Node::new("plain@200000"));
        wide.node_mut(plain)
            .unwrap()
            .set_property(Property::new("reg", cells(&[0, 0x20_0000, 0x1000])));

        let blob = wide.encode();
        let fdt = fdt_raw::Fdt::from_bytes(blob.as_ref()).unwrap();
        let regions: alloc::vec::Vec<_> = reserved_node_regions(&fdt).collect();
        assert_eq!(regions.as_slice(), &[Err(("wide@100000", LAYOUT))]);

        // A nested descendant is not a static child of the bus either, but a
        // plain descendant keeps the historical reservation.
        let mut nested = Fdt::new();
        let reserved = nested.add_node(nested.root_id(), Node::new("reserved-memory"));
        let bus = nested.node_mut(reserved).unwrap();
        bus.set_property(Property::new("#address-cells", cells(&[1])));
        bus.set_property(Property::new("#size-cells", cells(&[1])));
        let wrapper = nested.add_node(reserved, Node::new("wrapper"));
        // `#address-cells` and `#size-cells` describe a node's immediate children,
        // so a wrapper that omits them hands its children the default 2/1 width
        // instead of the bus's 1/1. The claims below are encoded with 1/1, so the
        // wrapper has to declare it: otherwise the plain reservation would be a
        // tuple no `reg` reader can consume and the historical plain skip would
        // drop the range this test asserts, while the `no-map` sibling is refused
        // for its layout alone.
        let wrapper_node = nested.node_mut(wrapper).unwrap();
        wrapper_node.set_property(Property::new("#address-cells", cells(&[1])));
        wrapper_node.set_property(Property::new("#size-cells", cells(&[1])));
        let claim = nested.add_node(wrapper, Node::new("nested@300000"));
        let node = nested.node_mut(claim).unwrap();
        node.set_property(Property::new("reg", cells(&[0x30_0000, 0x1000])));
        node.set_property(Property::new("no-map", alloc::vec::Vec::new()));
        let plain = nested.add_node(wrapper, Node::new("plain@400000"));
        nested
            .node_mut(plain)
            .unwrap()
            .set_property(Property::new("reg", cells(&[0x40_0000, 0x1000])));

        let blob = nested.encode();
        let fdt = fdt_raw::Fdt::from_bytes(blob.as_ref()).unwrap();
        let regions: alloc::vec::Vec<_> = reserved_node_regions(&fdt).collect();
        assert_eq!(
            regions.as_slice(),
            &[
                Err(("nested@300000", LAYOUT)),
                Ok((0x40_0000..0x40_1000, MemoryType::Reserved)),
            ]
        );
    }

    #[test]
    fn firmware_no_map_claim_cannot_be_dropped() {
        use fdt_raw::RegInfo;

        // An ordinary reservation keeps ignoring tuples it cannot use.
        assert_eq!(
            reserved_node_range(RegInfo::new(0x1000, None), MemoryType::Reserved),
            Ok(None)
        );
        assert_eq!(
            reserved_node_range(RegInfo::new(0x1000, None), MemoryType::ReservedNoMap),
            Err("firmware no-map reservation has no size")
        );
        assert_eq!(
            reserved_node_range(RegInfo::new(u64::MAX, Some(0x2000)), MemoryType::Reserved),
            Ok(None)
        );
        assert_eq!(
            reserved_node_range(
                RegInfo::new(u64::MAX, Some(0x2000)),
                MemoryType::ReservedNoMap
            ),
            Err("firmware no-map reservation is out of range")
        );
        // A zero-length claim protects nothing, so an enabled `no-map` node
        // cannot use it to reserve its range as ordinary RAM either.
        assert_eq!(
            reserved_node_range(RegInfo::new(0x1000, Some(0)), MemoryType::Reserved),
            Ok(None)
        );
        assert_eq!(
            reserved_node_range(RegInfo::new(0x1000, Some(0)), MemoryType::ReservedNoMap),
            Err("firmware no-map reservation is empty")
        );
        assert_eq!(
            page_aligned_cover(0x10_0800..0x10_0fff),
            Some(0x10_0000..0x10_1000)
        );
        assert_eq!(page_aligned_cover(0x1000..usize::MAX), None);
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
