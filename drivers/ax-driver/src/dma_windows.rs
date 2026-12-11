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
//! # Identity steps
//!
//! A bus crossed without a non-empty `dma-ranges` passes the same numeric
//! address on both sides, which is the Linux DMA quirk documented in
//! `of_translate_one`, so it contributes no window. It still bounds what may
//! pass: the same number must stay representable in the cells both sides
//! declare, and a bus with a single address cell cannot carry an address above
//! `u32::MAX`. The bound applies to the side that is being crossed at that point,
//! so an identity link above a layer limits the parent addresses that layer
//! translates onto while a high child address still survives, and an identity
//! link below a layer limits only the child addresses reached there. Limits are
//! never carried across a real layer, and only the surviving part of a range is
//! kept: both sides keep their offsets, no address bit is truncated, gaps stay
//! gaps, and unreachable fragments are dropped.
//!
//! Identity links are validated only for a chain that declares a window, with the
//! same exact one-or-two cell rule as a translation layer, so a chain without any
//! non-empty `dma-ranges` still reports `None` instead of failing on an implicit
//! bus. The device node is not a link: its `#address-cells` describes its
//! children, so it never becomes an identity step. The root is not a link either,
//! and a root that declares a non-empty `dma-ranges` is still rejected for having
//! no upstream bus.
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

/// One translation fragment produced while folding the step chain.
struct WindowFragment {
    /// Start in the address space directly below the step being folded.
    device_start: u64,
    /// Start in the topmost parent address space, which is CPU physical memory.
    phys_start: u64,
    len: u64,
}

/// One bus crossed on the way from a device to the CPU address space.
enum TranslationStep<'a> {
    /// A bus that declares a non-empty `dma-ranges` property.
    Layer(TranslationLayer<'a>),
    /// A numeric bus crossed without a declaration. Both sides carry the same
    /// number, so the step adds no window but bounds what can pass through.
    Identity {
        /// Bus that is crossed; carried for diagnostics only.
        node: NodeType<'a>,
        /// DMA parent of that bus, whose address cells bound the side above.
        dma_parent: Option<NodeType<'a>>,
    },
}

impl<'a> TranslationStep<'a> {
    /// Node of this step, used to locate errors and report the nearest bus.
    fn node(&self) -> NodeType<'a> {
        match self {
            Self::Layer(layer) => layer.node,
            Self::Identity { node, .. } => *node,
        }
    }

    fn is_layer(&self) -> bool {
        matches!(self, Self::Layer(_))
    }
}

/// Resolves the direct DMA windows one FDT device may use.
///
/// The result is built from the non-empty `dma-ranges` declarations of the
/// device node and its DMA ancestors, composed from the CPU side down. `None`
/// reports that no ancestor declares a translation layer, which the caller must
/// not read as proof of an identity-mapped bus.
pub fn dma_windows_from_fdt(info: &FdtInfo<'_>) -> Result<Option<DirectWindows>, OnProbeError> {
    let steps = declared_translation_steps(info)?;
    let Some(windows) = compose_direct_windows(&steps)? else {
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

/// Collects the steps crossed from the device up to the CPU address space.
///
/// Steps are returned from the device upward. A bus with an absent or
/// explicitly empty `dma-ranges` is an identity step: it adds no window, but it
/// bounds the addresses that may pass by what its own cells can represent.
fn declared_translation_steps<'a>(
    info: &FdtInfo<'a>,
) -> Result<Vec<TranslationStep<'a>>, OnProbeError> {
    let mut steps = Vec::new();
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
            steps.push(TranslationStep::Layer(parse_translation_layer(
                node,
                dma_parent,
                &property.data,
            )?));
        } else if tagged && node.parent().is_some() && tagged_pci_hop.is_none() {
            // The root is not a link: it owns no child address space.
            tagged_pci_hop = Some(node);
        } else if !tagged && node.id() != info.node.id() && node.parent().is_some() {
            // Every other crossed bus is an identity step. The device node is
            // not one: its cells describe its children, not its own address
            // space, and the root has no parent side.
            steps.push(TranslationStep::Identity { node, dma_parent });
        }

        let Some(parent) = dma_parent else {
            break;
        };
        node = parent;
    }

    if steps.iter().any(|step| step.is_layer())
        && let Some(hop) = tagged_pci_hop
    {
        return Err(OnProbeError::other(format!(
            "[{}] numeric dma-ranges cannot be described across the tagged PCI bus {}",
            info.node.path(),
            hop.path()
        )));
    }
    Ok(steps)
}

/// Inclusive last address the declared `#address-cells` of one bus can carry.
///
/// This reuses the exact one-or-two cell rule of a translation layer, including
/// its locatable rejection of wider, zero or malformed declarations, so an
/// implicit bus cannot silently widen or narrow a window by a guessed width.
fn numeric_cell_limit(node: NodeType<'_>) -> Result<u64, OnProbeError> {
    let cells = declared_cell_width(node, "#address-cells", DEFAULT_ADDRESS_CELLS)?;
    Ok(if cells == 1 {
        u64::from(u32::MAX)
    } else {
        u64::MAX
    })
}

/// Inclusive last address an identity link can pass on unchanged.
///
/// The same number has to stay representable on the child side and on the parent
/// side of the crossed bus, so the narrower declaration wins.
fn identity_limit(
    node: NodeType<'_>,
    dma_parent: Option<NodeType<'_>>,
) -> Result<u64, OnProbeError> {
    let child = numeric_cell_limit(node)?;
    match dma_parent {
        Some(parent) => Ok(child.min(numeric_cell_limit(parent)?)),
        None => Ok(child),
    }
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

/// Composes the crossed steps into physical-to-device windows.
///
/// `Ok(None)` reports that no step declares a translation layer.
fn compose_direct_windows(
    steps: &[TranslationStep<'_>],
) -> Result<Option<Vec<DirectWindow>>, OnProbeError> {
    if !steps.iter().any(|step| step.is_layer()) {
        // Identity steps describe no translation, so they never manufacture a
        // window set on their own and are not validated on their own either.
        return Ok(None);
    }
    let Some(device_path) = steps.first().map(|step| step.node().path()) else {
        return Ok(None);
    };

    // Folding starts at the step next to the CPU, whose parent side is already a
    // physical address, and moves one bus closer to the device per step.
    let mut fragments: Vec<WindowFragment> = Vec::new();
    let mut seeded = false;
    // Identity links above the topmost layer bound the parent addresses that
    // layer translates onto, and nothing below it.
    let mut top_limit = u64::MAX;

    for step in steps.iter().rev() {
        match step {
            TranslationStep::Identity { node, dma_parent } if !seeded => {
                top_limit = top_limit.min(identity_limit(*node, *dma_parent)?);
            }
            TranslationStep::Identity { node, dma_parent } => {
                // Below a translated layer the fragment already carries the child
                // address, so only this link's own limit applies to that side;
                // consecutive links therefore end up with the narrowest of them.
                retain_reachable(&mut fragments, identity_limit(*node, *dma_parent)?);
            }
            TranslationStep::Layer(layer) if !seeded => {
                seeded = true;
                fragments = seed_fragments(layer, top_limit);
            }
            TranslationStep::Layer(layer) => {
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
                            device_start: shifted(
                                range.child_start,
                                start - range.parent_start,
                                &path,
                            )?,
                            phys_start: shifted(
                                fragment.phys_start,
                                start - fragment.device_start,
                                &path,
                            )?,
                            len,
                        });
                    }
                }
                fragments = next;
            }
        }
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

/// Intersects one validated range with `0..=limit`.
///
/// Returns the surviving start and length, or `None` when the range starts above
/// the limit. Callers keep the shared length, so both address spaces stay
/// aligned and no address bit is truncated.
fn clamp_to_limit(start: u64, len: u64, limit: u64) -> Option<(u64, u64)> {
    if start > limit {
        return None;
    }
    let last = (start + (len - 1)).min(limit);
    Some((start, last - start + 1))
}

/// Keeps only the parts of each fragment an identity link can pass on.
///
/// A fragment below a translated layer already carries the child address, so the
/// limit applies to that side. Only the tail can be cut, which keeps both sides
/// aligned without truncating any address bit; a fragment that starts above the
/// limit is unreachable through the link.
fn retain_reachable(fragments: &mut Vec<WindowFragment>, limit: u64) {
    fragments.retain_mut(|fragment| {
        let Some((_, len)) = clamp_to_limit(fragment.device_start, fragment.len, limit) else {
            return false;
        };
        fragment.len = len;
        true
    });
}

/// Builds the first fragments from the layer next to the CPU.
///
/// Only the parent side is bounded by the identity links further up: an explicit
/// tuple may translate a high child address onto a low parent address, so the
/// child value must never be compared with that limit.
fn seed_fragments(layer: &TranslationLayer<'_>, parent_limit: u64) -> Vec<WindowFragment> {
    layer
        .ranges
        .iter()
        .filter_map(|range| {
            let (start, len) = clamp_to_limit(range.parent_start, range.len, parent_limit)?;
            // Parsing validated both ends, so shifting the child side by the
            // surviving offset stays inside the child range.
            Some(WindowFragment {
                device_start: range.child_start + (start - range.parent_start),
                phys_start: start,
                len,
            })
        })
        .collect()
}

/// Adds a validated in-range offset to an address.
fn shifted(base: u64, offset: u64, path: &str) -> Result<u64, OnProbeError> {
    base.checked_add(offset).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] dma-ranges offset {offset:#x} overflows address {base:#x}"
        ))
    })
}
