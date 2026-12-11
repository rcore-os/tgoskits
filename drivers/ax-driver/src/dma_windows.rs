//! Direct DMA windows declared by `dma-ranges` in the flattened device tree.
//!
//! A bus node declares `dma-ranges` to describe how the DMA addresses its
//! children emit translate into the address space of its parent bus. Every
//! entry is `(child-address, parent-address, length)`: the child side uses the
//! node's `#address-cells`, the parent side uses the parent bus
//! `#address-cells`, and the length uses the node's `#size-cells`. A cell
//! declaration the node does not provide falls back to the DTSpec default of
//! two address cells and one size cell.
//!
//! [`dma_windows_from_fdt`] walks the DMA parent chain from one device towards
//! the CPU and composes the declared layers from the CPU side down: the parent
//! side of a lower layer is intersected with the child side of the layer above
//! it, and only fragments reachable through every declared translation survive.
//! Each surviving fragment keeps the offsets of both sides, so disjoint windows
//! stay separate, gaps stay gaps, and a partially covered entry is truncated to
//! the reachable part instead of being dropped or stretched.
//!
//! # `None` does not prove identity mapping
//!
//! `Ok(None)` only reports that no node on the chain declares a non-empty
//! `dma-ranges`; the same reason makes Linux ignore an empty `dma-ranges` and
//! report that the path needs no translation layer. It is not evidence that the
//! platform bus is identity mapped: that decision belongs to the platform
//! constructor, which owns the outer hardware contract. Callers must not turn
//! `None` into a synthetic `0..=u64::MAX` window.
//!
//! Malformed storage, cell widths outside 1 or 2 cells (including the three
//! tagged cells of a PCI bus), overlapping entries in one layer, a missing
//! upstream bus, a DMA parent that is not the device-tree parent, cycles in the
//! DMA parent chain, and declarations that leave no reachable window are all
//! rejected with a locatable error instead of being reported as `None` or
//! silently truncated.
//!
//! A range must also be expressible by the cells its own side declares: with one
//! address cell the inclusive last address may not exceed `u32::MAX`, so a
//! range that would need more room is rejected rather than truncated. Linux bus
//! ops accept up to four address cells (`OF_CHECK_COUNTS`); this numeric parser
//! deliberately stops at two and reports wider layers as unsupported.
//!
//! # Tagged PCI hops
//!
//! Linux decides the cells of a bus by node type, not by the declared
//! `#address-cells`: `of_bus_pci_match` accepts `device_type` `pci`, `pciex`,
//! `vci` and `ht` (plus a node named `pcie`), and `of_bus_pci_count_cells` then
//! always reports three tagged address cells. A numeric window therefore cannot
//! be described across such a hop even when the hop itself declares no
//! `dma-ranges`, so this resolver rejects the chain and names the hop instead of
//! treating it as an identity link to PCI clients.

use alloc::{format, vec::Vec};
use core::num::NonZeroU64;

use dma_api::{DirectWindow, DirectWindows, DmaAddr, DmaPhysAddr};
use rdrive::{
    probe::{
        OnProbeError,
        fdt::{NodeId, NodeType},
    },
    register::FdtInfo,
};

/// DTSpec default for a bus that does not declare `#address-cells`.
const DEFAULT_ADDRESS_CELLS: u32 = 2;

/// DTSpec default for a bus that does not declare `#size-cells`.
const DEFAULT_SIZE_CELLS: u32 = 1;

/// Widest numeric cell field this parser combines into one `u64` value.
const MAX_SUPPORTED_CELLS: u32 = 2;

/// One `(child, parent, length)` entry of a bus `dma-ranges` property.
#[derive(Clone, Copy)]
struct DmaRange {
    /// First DMA address on the child (device) side of the translation.
    child_start: u64,
    /// First address on the parent (upstream) side of the translation.
    parent_start: u64,
    /// Byte length shared by both sides. Parsing rejects zero.
    len: u64,
}

impl DmaRange {
    /// Inclusive last DMA address of the child side.
    ///
    /// Parsing verified that this address is representable.
    fn child_last(self) -> u64 {
        self.child_start + (self.len - 1)
    }

    /// Inclusive last address of the parent side.
    ///
    /// Parsing verified that this address is representable.
    fn parent_last(self) -> u64 {
        self.parent_start + (self.len - 1)
    }
}

/// One bus that declares a non-empty `dma-ranges` property.
struct TranslationLayer<'a> {
    /// Bus that owns the property; carried for diagnostics only.
    node: NodeType<'a>,
    /// Validated entries in property order.
    ranges: Vec<DmaRange>,
}

/// One translation fragment produced while folding the layer chain.
struct WindowFragment {
    /// Start in the address space directly below the layer being folded.
    device_start: u64,
    /// Start in the topmost parent address space, which is CPU physical memory.
    phys_start: u64,
    len: u64,
}

/// Resolves the direct DMA windows one FDT device may use.
///
/// The result is built from the non-empty `dma-ranges` declarations of the
/// device node and its DMA ancestors, composed from the CPU side down. `None`
/// reports that no ancestor declares a translation layer, which the caller must
/// not read as proof of an identity-mapped bus.
pub fn dma_windows_from_fdt(info: &FdtInfo<'_>) -> Result<Option<DirectWindows>, OnProbeError> {
    let layers = declared_translation_layers(info)?;
    let Some(windows) = compose_direct_windows(&layers)? else {
        return Ok(None);
    };
    let windows = DirectWindows::new(windows).map_err(|error| {
        OnProbeError::other(format!(
            "[{}] declared dma-ranges do not form a usable direct window set: {error}",
            info.node.path()
        ))
    })?;
    Ok(Some(windows))
}

/// Collects the translation layers declared on the device DMA parent chain.
///
/// Layers are returned from the device upward. An absent or explicitly empty
/// `dma-ranges` means that single link needs no translation step, so it adds
/// neither a window nor a synthetic identity range.
fn declared_translation_layers<'a>(
    info: &FdtInfo<'a>,
) -> Result<Vec<TranslationLayer<'a>>, OnProbeError> {
    let mut layers = Vec::new();
    let mut visited: Vec<NodeId> = Vec::new();
    let mut tagged_pci_hop: Option<NodeType<'a>> = None;
    let mut node = info.node;
    loop {
        if visited.contains(&node.id()) {
            return Err(OnProbeError::other(format!(
                "[{}] DMA parent chain revisits a node, so dma-ranges cannot be ordered from the \
                 device to the CPU",
                node.path()
            )));
        }
        visited.push(node.id());

        let dma_parent = super::next_dma_parent(info, node);
        let declared = node
            .as_node()
            .get_property("dma-ranges")
            .filter(|property| !property.data.is_empty());
        let tagged = is_tagged_pci_bus(node);
        if let Some(property) = declared {
            if tagged {
                return Err(OnProbeError::other(format!(
                    "[{}] is a tagged PCI bus, so its dma-ranges child addresses are not plain \
                     numeric cells",
                    node.path()
                )));
            }
            layers.push(parse_translation_layer(node, dma_parent, &property.data)?);
        } else if tagged && node.parent().is_some() && tagged_pci_hop.is_none() {
            // The root is not a link: it owns no child address space to cross.
            tagged_pci_hop = Some(node);
        }

        let Some(parent) = dma_parent else {
            break;
        };
        node = parent;
    }

    if !layers.is_empty()
        && let Some(hop) = tagged_pci_hop
    {
        return Err(OnProbeError::other(format!(
            "[{}] numeric dma-ranges cannot be described across the tagged PCI bus {}",
            info.node.path(),
            hop.path()
        )));
    }
    Ok(layers)
}

/// Reports whether a node is a PCI bus, whose addresses are tagged cells.
///
/// This mirrors the Linux bus classification in `drivers/of/address.c`:
/// `of_bus_pci_match` accepts the `device_type` values `pci`, `pciex`, `vci`
/// and `ht`, and also a node whose name is `pcie`. `of_bus_pci_count_cells`
/// then forces three address cells and two size cells, so the declared
/// `#address-cells` must not be trusted for these nodes.
fn is_tagged_pci_bus(node: NodeType<'_>) -> bool {
    match node.as_node().device_type() {
        Some("pci" | "pciex" | "vci" | "ht") => true,
        _ => node.name() == "pcie" || node.name().starts_with("pcie@"),
    }
}

/// Parses one bus `dma-ranges` property after validating its cell widths.
fn parse_translation_layer<'a>(
    node: NodeType<'a>,
    dma_parent: Option<NodeType<'a>>,
    ranges: &[u8],
) -> Result<TranslationLayer<'a>, OnProbeError> {
    let path = node.path();
    let child_cells = declared_cell_width(node, "#address-cells", DEFAULT_ADDRESS_CELLS)?;
    let size_cells = declared_cell_width(node, "#size-cells", DEFAULT_SIZE_CELLS)?;

    let Some(parent) = dma_parent else {
        return Err(OnProbeError::other(format!(
            "[{path}] dma-ranges describes a parent address space, but this node has no DMA \
             parent bus"
        )));
    };
    if node.parent().map(|parent| parent.id()) != Some(parent.id()) {
        return Err(OnProbeError::other(format!(
            "[{path}] DMA parent {} is reached through a dma-mem interconnect path instead of the \
             device-tree parent, so the dma-ranges parent address width is unspecified",
            parent.path()
        )));
    }
    let parent_cells = declared_cell_width(parent, "#address-cells", DEFAULT_ADDRESS_CELLS)?;

    let tuple_cells = child_cells + parent_cells + size_cells;
    let tuple_bytes = 4 * tuple_cells as usize;
    if !ranges.len().is_multiple_of(tuple_bytes) {
        return Err(OnProbeError::other(format!(
            "[{path}] dma-ranges is {} bytes, which is not a whole number of {tuple_bytes}-byte \
             entries (child {child_cells} + parent {parent_cells} + size {size_cells} cells)",
            ranges.len()
        )));
    }

    let mut parsed = Vec::new();
    let mut position = 0;
    while position < ranges.len() {
        let child_start =
            read_cells(ranges, &mut position, child_cells).ok_or_else(|| truncated(&path))?;
        let parent_start =
            read_cells(ranges, &mut position, parent_cells).ok_or_else(|| truncated(&path))?;
        let len = read_cells(ranges, &mut position, size_cells).ok_or_else(|| truncated(&path))?;
        parsed.push(validated_range(
            &path,
            child_cells,
            parent_cells,
            child_start,
            parent_start,
            len,
        )?);
    }

    reject_overlaps(
        &path,
        "child",
        parsed
            .iter()
            .map(|range| (range.child_start, range.child_last())),
    )?;
    reject_overlaps(
        &path,
        "parent",
        parsed
            .iter()
            .map(|range| (range.parent_start, range.parent_last())),
    )?;
    Ok(TranslationLayer {
        node,
        ranges: parsed,
    })
}

/// Reads one already range-checked `dma-ranges` tuple.
fn validated_range(
    path: &str,
    child_cells: u32,
    parent_cells: u32,
    child_start: u64,
    parent_start: u64,
    len: u64,
) -> Result<DmaRange, OnProbeError> {
    if len == 0 {
        return Err(OnProbeError::other(format!(
            "[{path}] dma-ranges entry at child address {child_start:#x} has a zero length"
        )));
    }
    for (side, start, cells) in [
        ("child", child_start, child_cells),
        ("parent", parent_start, parent_cells),
    ] {
        let Some(last) = start.checked_add(len - 1) else {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges entry at {side} address {start:#x} with length {len:#x} \
                 exceeds the 64-bit address space"
            )));
        };
        // One cell can only carry a 32-bit address, so a range that ends above
        // `u32::MAX` cannot be described by the cells this side declares.
        let representable = if cells == 1 {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        if last > representable {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges {side} range {start:#x}..={last:#x} does not fit the {cells} \
                 address cell(s) declared for that side"
            )));
        }
    }
    Ok(DmaRange {
        child_start,
        parent_start,
        len,
    })
}

/// Rejects two entries of one layer that claim the same `side` addresses.
fn reject_overlaps(
    path: &str,
    side: &str,
    spans: impl Iterator<Item = (u64, u64)>,
) -> Result<(), OnProbeError> {
    let mut spans = spans.collect::<Vec<_>>();
    spans.sort_unstable();
    for pair in spans.windows(2) {
        if pair[0].1 >= pair[1].0 {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges maps overlapping {side} ranges {:#x}..={:#x} and \
                 {:#x}..={:#x}",
                pair[0].0, pair[0].1, pair[1].0, pair[1].1
            )));
        }
    }
    Ok(())
}

/// Reads the declared width of one cell-count property.
///
/// Only an absent property falls back to the DTSpec default: a declaration that
/// is not one 32-bit cell, and a width this numeric parser cannot combine into a
/// `u64`, are rejected instead of being guessed from an ancestor.
fn declared_cell_width(
    node: NodeType<'_>,
    property: &str,
    default: u32,
) -> Result<u32, OnProbeError> {
    let path = node.path();
    let Some(declared) = node.as_node().get_property(property) else {
        return Ok(default);
    };
    let width = declared.get_u32().ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] {property} must hold exactly one 32-bit cell"
        ))
    })?;
    if width == 0 || width > MAX_SUPPORTED_CELLS {
        let tagged = if width == MAX_SUPPORTED_CELLS + 1 {
            "; tagged PCI addresses (phys.hi/phys.mid/phys.lo) are not plain address cells"
        } else {
            ""
        };
        return Err(OnProbeError::other(format!(
            "[{path}] {property} declares {width} cells, but dma-ranges translation supports 1 or \
             {MAX_SUPPORTED_CELLS} cells{tagged}"
        )));
    }
    Ok(width)
}

/// Reads `width` big-endian cells at `position`, then advances the cursor.
fn read_cells(bytes: &[u8], position: &mut usize, width: u32) -> Option<u64> {
    let mut value = 0u64;
    for _ in 0..width {
        let end = (*position).checked_add(4)?;
        let cell = <[u8; 4]>::try_from(bytes.get(*position..end)?).ok()?;
        value = (value << 32) | u64::from(u32::from_be_bytes(cell));
        *position = end;
    }
    Some(value)
}

fn truncated(path: &str) -> OnProbeError {
    OnProbeError::other(format!(
        "[{path}] dma-ranges entry ends before its child, parent and size cells are complete"
    ))
}

/// Composes the layer chain into physical-to-device windows.
///
/// `Ok(None)` reports that the chain declares no translation layer.
fn compose_direct_windows(
    layers: &[TranslationLayer<'_>],
) -> Result<Option<Vec<DirectWindow>>, OnProbeError> {
    let Some((cpu_side, device_side)) = layers.split_last() else {
        return Ok(None);
    };
    let device_path = layers[0].node.path();

    // Folding starts at the layer next to the CPU, whose parent side is already
    // a physical address, and moves one bus closer to the device per step.
    let mut fragments = cpu_side
        .ranges
        .iter()
        .map(|range| WindowFragment {
            device_start: range.child_start,
            phys_start: range.parent_start,
            len: range.len,
        })
        .collect::<Vec<_>>();

    for layer in device_side.iter().rev() {
        let path = layer.node.path();
        let mut next = Vec::new();
        for fragment in &fragments {
            for range in &layer.ranges {
                let Some((start, len)) = intersect_ranges(
                    fragment.device_start,
                    fragment.len,
                    range.parent_start,
                    range.len,
                ) else {
                    continue;
                };
                next.push(WindowFragment {
                    device_start: shifted(range.child_start, start - range.parent_start, &path)?,
                    phys_start: shifted(fragment.phys_start, start - fragment.device_start, &path)?,
                    len,
                });
            }
        }
        fragments = next;
    }

    if fragments.is_empty() {
        return Err(OnProbeError::other(format!(
            "[{device_path}] declared dma-ranges leave no DMA window that stays reachable through \
             every translation layer"
        )));
    }

    let mut windows = Vec::with_capacity(fragments.len());
    for fragment in fragments {
        let len = NonZeroU64::new(fragment.len).ok_or_else(|| {
            OnProbeError::other(format!(
                "[{device_path}] dma-ranges composition produced a zero-length window"
            ))
        })?;
        let window = DirectWindow::new(
            DmaPhysAddr::new(fragment.phys_start),
            DmaAddr::from(fragment.device_start),
            len,
        )
        .map_err(|error| {
            OnProbeError::other(format!(
                "[{device_path}] composed DMA window is not directly usable: {error}"
            ))
        })?;
        windows.push(window);
    }
    Ok(Some(windows))
}

/// Intersects two inclusive address ranges.
///
/// Both ranges were validated when parsed, so the result stays inside both and
/// its length fits in `u64`.
fn intersect_ranges(
    first_start: u64,
    first_len: u64,
    second_start: u64,
    second_len: u64,
) -> Option<(u64, u64)> {
    let start = first_start.max(second_start);
    let last = (first_start + (first_len - 1)).min(second_start + (second_len - 1));
    (start <= last).then(|| (start, last - start + 1))
}

/// Adds a validated in-range offset to an address.
fn shifted(base: u64, offset: u64, path: &str) -> Result<u64, OnProbeError> {
    base.checked_add(offset).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] dma-ranges offset {offset:#x} overflows address {base:#x}"
        ))
    })
}
