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
//! Malformed storage, cell widths outside 1 or 2 cells on a plain numeric bus,
//! overlapping entries in one layer, a missing upstream bus, a DMA parent that
//! is not the device-tree parent, cycles in the DMA parent chain, and
//! declarations that leave no reachable window are all rejected with a locatable
//! error instead of being reported as `None` or silently truncated.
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
//! `vci` and `ht` (plus a node named `pcie`), `of_bus_pci_count_cells` then
//! always reports three address cells and two size cells for such a node, and the
//! PCI bus carries one flag cell (`of_busses[]`). The first address cell of an
//! entry is therefore a tag, not address bits, so a numeric window cannot be read
//! across such a bus: the entry would be misinterpreted cell by cell.
//!
//! [`dma_windows_from_fdt`] therefore keeps refusing a tagged hop that declares a
//! non-empty `dma-ranges`, and refuses a numeric window above a tagged hop that
//! declares none. It never treats the hop as an identity link, because crossing it
//! towards PCI clients needs a translation the device tree did not state.
//!
//! # Tagged PCI root windows
//!
//! `of_bus_pci_get_flags` reads the space class from bits 25:24 of that tag,
//! `of_pci_range_parser_one` takes the bus address from the remaining two cells
//! (`of_read_number(range + flag_cells, na - flag_cells)` with one flag cell), and
//! `of_dma_get_range` records that value as `dma_start` next to the translated CPU
//! start and the entry length. [`endpoint_dma_windows`] reads exactly that shape
//! for the PCI requester path, which owns the endpoint's device-tree identity and
//! the identifier of the root controller that enumerated it. The VirtIO MMIO
//! binder keeps reading [`dma_windows_from_fdt`], so a tagged hop stays refused
//! there instead of publishing another bus's translation as that transport's.
//!
//! The reader accepts one tagged PCI bus only in the shape that proves a single
//! requester's DMA addresses: the bus directly parents the requester, it declares
//! a non-empty `dma-ranges`, its own parent is a plain numeric bus, no second
//! tagged bus sits beside it, and the requester declares no layer of its own.
//! Every entry must be a whole-root memory declaration, so the space class is
//! 32- or 64-bit memory, the tag's reserved bits and its bus, device, function and
//! register fields are zero, which keeps the entry covering every requester under
//! that root instead of selecting one device. A 32-bit memory class must carry a
//! zero `phys.mid` and a range that ends inside 32 bits, and a 64-bit class is
//! bounded like a numeric side of two cells.
//!
//! Only the space class and the prefetchable flag of a tag are read here, because
//! only those have an authoritative reading in `of_bus_pci_get_flags` (bits 25:24
//! select the space and bit 30 is recorded as `IORESOURCE_PREFETCH`, never as part
//! of the address). Bits 31 and 29 carry a firmware relocation or aliasing
//! statement that this numeric window cannot honour, and this resolver has no
//! source that pins their meaning, so an entry that sets either bit is refused
//! instead of being read as a fixed mapping. I/O space, configuration space, a
//! device-selective tag, and any further tagged bus are refused for the same
//! reason.
//!
//! Every width the reader reads must be declared on the chain. Linux inherits
//! the nearest ancestor declaration (`of_bus_n_addr_cells`), while this resolver
//! applies the DTSpec default to an absent property; the two readings differ, so an
//! implicit width is refused instead of being resolved under the weaker rule. The
//! tagged bus itself is exempt, because `of_bus_pci_count_cells` fixes its widths.

use alloc::{format, vec::Vec};
use core::num::NonZeroU64;

use dma_api::{DirectWindow, DirectWindows, DmaAddr, DmaPhysAddr};
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
use fdt_edit::PciSpace;
use rdrive::probe::{
    OnProbeError,
    fdt::{NodeId, NodeType, Phandle},
};
#[cfg(any(test, feature = "virtio-blk", feature = "virtio-net"))]
use rdrive::register::FdtInfo;

use crate::binding_resolver::next_dma_parent;

/// DTSpec default for a bus that does not declare `#address-cells`.
const DEFAULT_ADDRESS_CELLS: u32 = 2;

/// DTSpec default for a bus that does not declare `#size-cells`.
const DEFAULT_SIZE_CELLS: u32 = 1;

/// Widest numeric cell field this parser combines into one `u64` value.
const MAX_SUPPORTED_CELLS: u32 = 2;

// The tagged reader is compiled for the PCI controllers that own a requester, so
// both the crate tests and those probes cover it.

/// Address cells a PCI bus always uses, as `of_bus_pci_count_cells` reports.
///
/// The declared `#address-cells` of such a node never changes this width, so the
/// same count is used for every tagged entry.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
const PCI_ADDRESS_CELLS: u32 = 3;

/// Size cells a PCI bus always uses, as `of_bus_pci_count_cells` reports.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
const PCI_SIZE_CELLS: u32 = 2;

/// Tag bits that carry the PCI space class (`ss` of `npt000ss`).
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
const PCI_SPACE_CLASS_MASK: u32 = 0x0300_0000;

/// Tag bits that state a firmware relocation or aliasing of the entry.
///
/// `of_bus_pci_get_flags` never reads them, and no source this resolver relies on
/// pins their meaning, so a declaration that sets one is refused instead of being
/// read as a fixed mapping.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
const PCI_UNINTERPRETED_MASK: u32 = 0xa000_0000;

/// Tag bits the PCI bus binding reserves, which a declaration must leave zero.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
const PCI_RESERVED_MASK: u32 = 0x1c00_0000;

/// Tag bits that select a bus, device, function and register instead of naming an
/// address inside the bus.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
const PCI_SELECTOR_MASK: u32 = 0x00ff_ffff;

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

/// One PCI bus address a tagged `dma-ranges` entry declares.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
struct PciTaggedAddress {
    /// Space class the tag declares, which fixes the width of the address.
    space: PciSpace,
    /// Bus address carried by the numeric cells of the tag.
    address: u64,
}

#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
impl PciTaggedAddress {
    /// Decodes the tagged child address of one PCI `dma-ranges` entry.
    ///
    /// The tag layout is the PCI bus binding one: `npt000ss` attributes above a
    /// bus, device, function and register selector. Linux maps only the two
    /// numeric cells and compares the space class of an entry with the class of
    /// the address it translates (`of_bus_pci_map` through `of_bus_pci_get_flags`),
    /// so a tag that does not describe one whole-root fixed memory window is
    /// refused here instead of being flattened into an address it does not carry.
    fn parse(path: &str, tag: u32, mid: u32, lo: u32) -> Result<Self, OnProbeError> {
        let space = match tag & PCI_SPACE_CLASS_MASK {
            // The three space classes `of_bus_pci_get_flags` names, in tag order.
            0x0100_0000 => {
                return Err(OnProbeError::other(format!(
                    "[{path}] dma-ranges entry {mid:#x}:{lo:#x} declares PCI I/O space, which \
                     carries no DMA memory address"
                )));
            }
            0x0200_0000 => PciSpace::Memory32,
            0x0300_0000 => PciSpace::Memory64,
            _ => {
                return Err(OnProbeError::other(format!(
                    "[{path}] dma-ranges entry {mid:#x}:{lo:#x} declares PCI configuration space, \
                     which carries no DMA memory address"
                )));
            }
        };
        if tag & PCI_UNINTERPRETED_MASK != 0 {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges entry tag {tag:#010x} sets PCI tag bits {:#010x} that state \
                 a relocation or aliasing this window cannot honour",
                tag & PCI_UNINTERPRETED_MASK
            )));
        }
        if tag & PCI_RESERVED_MASK != 0 {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges entry tag {tag:#010x} sets reserved PCI address bits {:#010x}",
                tag & PCI_RESERVED_MASK
            )));
        }
        if tag & PCI_SELECTOR_MASK != 0 {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges entry tag {tag:#010x} selects one PCI device or register \
                 instead of describing the whole root bus"
            )));
        }
        if matches!(space, PciSpace::Memory32) && mid != 0 {
            return Err(OnProbeError::other(format!(
                "[{path}] dma-ranges entry {mid:#x}:{lo:#x} declares 32-bit PCI memory space, so \
                 its address may not need the high 32 bits"
            )));
        }
        Ok(Self {
            space,
            address: (u64::from(mid) << 32) | u64::from(lo),
        })
    }

    /// Address cells this space class can express.
    ///
    /// Reusing the numeric cell bound keeps one rule for every side: a 32-bit
    /// memory class cannot carry the end of a range above `u32::MAX`, exactly like
    /// a numeric side of one cell. I/O space never reaches here, because parsing
    /// rejects it before this value is built.
    fn address_cells(&self) -> u32 {
        match self.space {
            PciSpace::Memory64 => 2,
            PciSpace::Memory32 | PciSpace::IO => 1,
        }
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

/// A tagged PCI bus seen on the DMA parent chain.
///
/// Only one such bus may appear, and it has to be the root that directly parents
/// the requester, because that is the only place where a `dma-ranges` entry
/// describes the requester's own DMA addresses instead of a bridge's view of a
/// downstream bus.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
struct TaggedBus<'a> {
    /// The bus itself, carried for diagnostics.
    node: NodeType<'a>,
    /// Whether the bus declares the tagged window set this resolver reads.
    declared: bool,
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

/// Outcome of reading non-PCI `dma-ranges` declarations along a requester's chain.
///
/// Distinguishes non-empty translation windows, an explicit empty `dma-ranges;`
/// (identity pass-through with no declared RAM bounds), and complete absence
/// (not a declaration).
#[derive(Debug)]
pub(crate) enum FdtDmaRanges {
    /// At least one ancestor declared non-empty `dma-ranges`.
    Windows(DirectWindows),
    /// At least one crossed bus declared an empty `dma-ranges;` and none
    /// declared non-empty windows.
    Empty,
    /// Neither the requester nor any crossed bus declared `dma-ranges`.
    Missing,
}

/// Resolves the non-PCI `dma-ranges` state for one explicit requester node.
pub(crate) fn fdt_dma_ranges<'a>(
    requester: NodeType<'a>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<FdtDmaRanges, OnProbeError> {
    let (steps, saw_empty) = declared_translation_steps(requester, by_phandle)?;
    match windows_from_steps(requester, &steps)? {
        Some(windows) => Ok(FdtDmaRanges::Windows(windows)),
        None if saw_empty => Ok(FdtDmaRanges::Empty),
        None => Ok(FdtDmaRanges::Missing),
    }
}

/// Resolves the direct DMA windows one FDT device may use.
///
/// The result is built from the non-empty `dma-ranges` declarations of the
/// device node and its DMA ancestors, composed from the CPU side down. `None`
/// reports that no ancestor declares a translation layer, which the caller must
/// not read as proof of an identity-mapped bus. A tagged PCI bus is refused,
/// because its child addresses are not plain cells; the PCI requester path reads
/// that shape through [`endpoint_dma_windows`] instead.
#[cfg(any(test, feature = "virtio-blk", feature = "virtio-net"))]
pub(crate) fn dma_windows_from_fdt(
    info: &FdtInfo<'_>,
) -> Result<Option<DirectWindows>, OnProbeError> {
    match fdt_dma_ranges(info.node, &|phandle| info.get_by_phandle(phandle))? {
        FdtDmaRanges::Windows(windows) => Ok(Some(windows)),
        FdtDmaRanges::Empty | FdtDmaRanges::Missing => Ok(None),
    }
}

/// Reads the tagged PCI root window set of one requester.
///
/// `requester` is the endpoint node the caller matched to its enumerated address,
/// `root` is the node id of the controller that enumerated it, and `by_phandle`
/// resolves the DMA interconnect path. The chain must cross exactly that root, so a
/// window set is only ever returned for the firmware view of the same requester and
/// the same root; the module documentation lists the shape it requires and the tag
/// bits it refuses.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
pub(crate) fn endpoint_dma_windows<'a>(
    requester: NodeType<'a>,
    root: NodeId,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<DirectWindows>, OnProbeError> {
    windows_from_steps(requester, &tagged_root_steps(requester, root, by_phandle)?)
}

/// Reads the tagged PCI root window set directly from the enumerating root
/// controller node, including for endpoints without an independent device tree
/// node or endpoints enumerated behind PCI-to-PCI bridges.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
pub(crate) fn root_dma_windows<'a>(
    root: NodeType<'a>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<DirectWindows>, OnProbeError> {
    if !is_tagged_pci_bus(root) {
        return Err(OnProbeError::other(format!(
            "[{}] is not a tagged PCI bus, so its dma-ranges cannot be read as PCI root windows",
            root.path()
        )));
    }
    let steps = collect_tagged_steps(root, root.id(), false, by_phandle)?;
    windows_from_steps(root, &steps)
}

/// Composes one crossed-step chain into the window set of its requester.
///
/// `Ok(None)` reports that no step declares a translation layer.
fn windows_from_steps(
    requester: NodeType<'_>,
    steps: &[TranslationStep<'_>],
) -> Result<Option<DirectWindows>, OnProbeError> {
    let Some(windows) = compose_direct_windows(steps)? else {
        return Ok(None);
    };
    let windows = DirectWindows::new(windows).map_err(|error| {
        OnProbeError::other(format!(
            "[{}] declared dma-ranges do not form a usable direct window set: {error}",
            requester.path()
        ))
    })?;
    Ok(Some(windows))
}

/// Collects the steps crossed from the device up to the CPU address space.
///
/// Steps are returned from the device upward. A bus with an absent or
/// explicitly empty `dma-ranges` is an identity step: it adds no window, but it
/// bounds the addresses that may pass by what its own cells can represent. A
/// tagged PCI bus is never an identity link: a window it declares cannot be read
/// as plain cells, and a hop that declares none proves nothing about how its
/// clients reach the CPU.
fn declared_translation_steps<'a>(
    requester: NodeType<'a>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<(Vec<TranslationStep<'a>>, bool), OnProbeError> {
    let mut steps = Vec::new();
    let mut visited: Vec<NodeId> = Vec::new();
    let mut tagged_pci_hop: Option<NodeType<'a>> = None;
    let mut saw_empty = false;
    let mut node = requester;
    loop {
        if visited.contains(&node.id()) {
            return Err(OnProbeError::other(format!(
                "[{}] DMA parent chain revisits a node, so dma-ranges cannot be ordered from the \
                 device to the CPU",
                node.path()
            )));
        }
        visited.push(node.id());

        let dma_parent = next_dma_parent(by_phandle, node);
        let property = node.as_node().get_property("dma-ranges");
        let declared = property.filter(|property| !property.data.is_empty());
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
        } else if !tagged && node.id() != requester.id() && node.parent().is_some() {
            // Distinguish an explicit empty `dma-ranges;` (identity link) from
            // an omitted property while keeping both as identity hops when an
            // ancestor supplies a real translation layer.
            if property.is_some() {
                saw_empty = true;
            }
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
            requester.path(),
            hop.path()
        )));
    }
    Ok((steps, saw_empty))
}

/// Collects the steps of one requester under a tagged PCI root.
///
/// This is the walk of the tagged reader. It accepts one tagged bus, and only
/// in the shape that proves this requester's DMA addresses: the bus directly
/// parents the requester, no second tagged bus or requester-side layer sits beside
/// it, and every width on the chain is declared. A tagged bus that declares no
/// window still contributes nothing, so a chain without a declared window reports
/// `None` just like the numeric entry.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
fn tagged_root_steps<'a>(
    requester: NodeType<'a>,
    root: NodeId,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Vec<TranslationStep<'a>>, OnProbeError> {
    collect_tagged_steps(requester, root, true, by_phandle)
}

#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
fn collect_tagged_steps<'a>(
    start: NodeType<'a>,
    expected_root: NodeId,
    require_direct_child: bool,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Vec<TranslationStep<'a>>, OnProbeError> {
    let mut steps: Vec<TranslationStep<'a>> = Vec::new();
    let mut visited: Vec<NodeId> = Vec::new();
    let mut tagged_bus: Option<TaggedBus<'a>> = None;
    let mut node = start;
    loop {
        if visited.contains(&node.id()) {
            return Err(OnProbeError::other(format!(
                "[{}] DMA parent chain revisits a node, so dma-ranges cannot be ordered from the \
                 device to the CPU",
                node.path()
            )));
        }
        visited.push(node.id());

        let dma_parent = next_dma_parent(by_phandle, node);
        let declared = node
            .as_node()
            .get_property("dma-ranges")
            .filter(|property| !property.data.is_empty());
        if is_tagged_pci_bus(node) {
            if let Some(previous) = &tagged_bus {
                return Err(OnProbeError::other(format!(
                    "[{}] crosses two tagged PCI buses ({} and {}), and PCI-to-PCI bridge \
                     translation is not part of a dma-ranges chain",
                    start.path(),
                    previous.node.path(),
                    node.path(),
                )));
            }
            // Only a root bus that directly parents the requester can describe
            // its DMA addresses: a bus deeper in a PCI hierarchy would need the
            // bridge translation this reader does not model.
            if require_direct_child && start.parent().map(|parent| parent.id()) != Some(node.id()) {
                return Err(OnProbeError::other(format!(
                    "[{}] reaches the tagged PCI bus {} through another bus, but only a PCI root \
                     that directly parents the requester describes its DMA addresses",
                    start.path(),
                    node.path(),
                )));
            }
            // The chain has to cross the very controller that enumerated this
            // requester, so a second root with an equal-looking window cannot
            // stand in for it.
            if node.id() != expected_root {
                return Err(OnProbeError::other(format!(
                    "[{}] is parented by the tagged PCI bus {}, which is not the controller that \
                     enumerated it",
                    start.path(),
                    node.path(),
                )));
            }
            // A layer the requester declares itself would have to be composed
            // inside the PCI address space, whose parent side this declaration
            // does not describe.
            if steps.iter().any(|step| step.is_layer()) {
                return Err(OnProbeError::other(format!(
                    "[{}] declares its own dma-ranges below the tagged PCI root {}, whose child \
                     side would then have to live inside the PCI address space",
                    start.path(),
                    node.path(),
                )));
            }
            tagged_bus = Some(TaggedBus {
                node,
                declared: declared.is_some(),
            });
            if let Some(property) = declared {
                steps.push(TranslationStep::Layer(parse_pci_translation_layer(
                    node,
                    dma_parent,
                    &property.data,
                )?));
            }
        } else if let Some(property) = declared {
            steps.push(TranslationStep::Layer(parse_translation_layer(
                node,
                dma_parent,
                &property.data,
            )?));
        } else if node.id() != start.id() && node.parent().is_some() {
            steps.push(TranslationStep::Identity { node, dma_parent });
        }

        let Some(parent) = dma_parent else {
            break;
        };
        node = parent;
    }

    if let Some(tagged) = tagged_bus
        && !tagged.declared
        && steps.iter().any(|step| step.is_layer())
    {
        return Err(OnProbeError::other(format!(
            "[{}] numeric dma-ranges cannot be described across the tagged PCI bus {}, which \
             declares no window of its own",
            start.path(),
            tagged.node.path(),
        )));
    }
    require_declared_chain_widths(&steps, by_phandle)?;
    Ok(steps)
}

/// Requires every width a tagged chain reads to be declared on the chain.
///
/// Linux inherits the nearest ancestor declaration (`of_bus_n_addr_cells` and
/// `of_bus_n_size_cells`), while this resolver applies the DTSpec default to an
/// absent property. The two readings differ, so a tagged chain that leaves a width
/// implicit is refused instead of being resolved under the weaker rule. The tagged
/// bus itself is exempt, because `of_bus_pci_count_cells` fixes its widths.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
fn require_declared_chain_widths<'a>(
    steps: &[TranslationStep<'a>],
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<(), OnProbeError> {
    for step in steps {
        match step {
            TranslationStep::Layer(layer) if is_tagged_pci_bus(layer.node) => {
                let Some(parent) = next_dma_parent(by_phandle, layer.node) else {
                    continue;
                };
                require_declared_width(parent, "#address-cells")?;
            }
            TranslationStep::Layer(layer) => {
                require_declared_width(layer.node, "#address-cells")?;
                require_declared_width(layer.node, "#size-cells")?;
            }
            TranslationStep::Identity { node, dma_parent } => {
                require_declared_width(*node, "#address-cells")?;
                if let Some(parent) = dma_parent {
                    require_declared_width(*parent, "#address-cells")?;
                }
            }
        }
    }
    Ok(())
}

/// Requires one cell-width property to be declared instead of defaulted.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
fn require_declared_width(node: NodeType<'_>, property: &str) -> Result<(), OnProbeError> {
    if node.as_node().get_property(property).is_none() {
        return Err(OnProbeError::other(format!(
            "[{}] does not declare {property}, so this width would come from the DTSpec default \
             while Linux inherits an ancestor declaration",
            node.path()
        )));
    }
    Ok(())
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

/// Parses one numeric bus `dma-ranges` property after validating its cell widths.
fn parse_translation_layer<'a>(
    node: NodeType<'a>,
    dma_parent: Option<NodeType<'a>>,
    ranges: &[u8],
) -> Result<TranslationLayer<'a>, OnProbeError> {
    let path = node.path();
    let child_cells = declared_cell_width(node, "#address-cells", DEFAULT_ADDRESS_CELLS)?;
    let size_cells = declared_cell_width(node, "#size-cells", DEFAULT_SIZE_CELLS)?;
    let parent_cells = range_layout(&path, node, dma_parent, child_cells, size_cells, ranges)?;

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

    validated_layer(node, &path, parsed)
}

/// Parses the `dma-ranges` of one tagged PCI root bus.
///
/// `of_bus_pci_count_cells` forces the widths of such a bus, so the declared
/// widths are only checked against them, and every child address is read through
/// [`PciTaggedAddress`] instead of being treated as plain cells.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
fn parse_pci_translation_layer<'a>(
    node: NodeType<'a>,
    dma_parent: Option<NodeType<'a>>,
    ranges: &[u8],
) -> Result<TranslationLayer<'a>, OnProbeError> {
    let path = node.path();
    require_pci_cell_width(&path, node, "#address-cells", PCI_ADDRESS_CELLS)?;
    require_pci_cell_width(&path, node, "#size-cells", PCI_SIZE_CELLS)?;
    let parent_cells = range_layout(
        &path,
        node,
        dma_parent,
        PCI_ADDRESS_CELLS,
        PCI_SIZE_CELLS,
        ranges,
    )?;

    let mut parsed = Vec::new();
    let mut position = 0;
    while position < ranges.len() {
        let tag = read_cells(ranges, &mut position, 1).ok_or_else(|| truncated(&path))? as u32;
        let mid = read_cells(ranges, &mut position, 1).ok_or_else(|| truncated(&path))? as u32;
        let lo = read_cells(ranges, &mut position, 1).ok_or_else(|| truncated(&path))? as u32;
        let address = PciTaggedAddress::parse(&path, tag, mid, lo)?;
        let parent_start =
            read_cells(ranges, &mut position, parent_cells).ok_or_else(|| truncated(&path))?;
        let len =
            read_cells(ranges, &mut position, PCI_SIZE_CELLS).ok_or_else(|| truncated(&path))?;
        parsed.push(validated_range(
            &path,
            address.address_cells(),
            parent_cells,
            address.address,
            parent_start,
            len,
        )?);
    }

    validated_layer(node, &path, parsed)
}

/// Resolves the parent side width of one `dma-ranges` property and requires whole
/// entries.
///
/// `child_cells` and `size_cells` describe the declaring bus's own side. The
/// parent side always uses the `#address-cells` of the upstream bus, and that bus
/// has to be the device-tree parent: a `dma-mem` interconnect path leaves the
/// parent address width unspecified.
fn range_layout(
    path: &str,
    node: NodeType<'_>,
    dma_parent: Option<NodeType<'_>>,
    child_cells: u32,
    size_cells: u32,
    ranges: &[u8],
) -> Result<u32, OnProbeError> {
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
    Ok(parent_cells)
}

/// Rejects overlapping entries of one parsed layer and keeps property order.
fn validated_layer<'a>(
    node: NodeType<'a>,
    path: &str,
    parsed: Vec<DmaRange>,
) -> Result<TranslationLayer<'a>, OnProbeError> {
    reject_overlaps(
        path,
        "child",
        parsed
            .iter()
            .map(|range| (range.child_start, range.child_last())),
    )?;
    reject_overlaps(
        path,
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

/// Requires a PCI bus to use the cell widths its bus type forces.
///
/// Linux never reads these properties on such a node, because
/// `of_bus_pci_count_cells` always reports three address cells and two size cells.
/// A declaration that disagrees is refused instead of ignored: reading the
/// property with the declared width would misread every entry. An absent
/// declaration is accepted, because the bus type already fixes the width.
#[cfg(any(
    test,
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
fn require_pci_cell_width(
    path: &str,
    node: NodeType<'_>,
    property: &str,
    expected: u32,
) -> Result<(), OnProbeError> {
    let Some(declared) = node.as_node().get_property(property) else {
        return Ok(());
    };
    let width = declared.get_u32().ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] {property} must hold exactly one 32-bit cell"
        ))
    })?;
    if width != expected {
        return Err(OnProbeError::other(format!(
            "[{path}] {property} declares {width} cells, but a tagged PCI bus always uses \
             {expected}"
        )));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use alloc::{format, string::String, vec, vec::Vec};

    use fdt_edit::{Fdt, Node, NodeId, Property};

    use super::endpoint_dma_windows;

    /// One declared window as `(physical start, device start, length)`.
    type Window = (u64, u64, u64);

    fn u32_cells(name: &str, values: &[u32]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(&value.to_be_bytes());
        }
        Property::new(name, data)
    }

    fn set_cells(fdt: &mut Fdt, node: NodeId, name: &str, values: &[u32]) {
        fdt.node_mut(node)
            .unwrap()
            .set_property(u32_cells(name, values));
    }

    fn set_strings(fdt: &mut Fdt, node: NodeId, name: &str, values: &[&str]) {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        fdt.node_mut(node)
            .unwrap()
            .set_property(Property::new(name, data));
    }

    /// Adds one tagged PCI root that parents one requester and declares `ranges`.
    fn tagged_root(fdt: &mut Fdt, name: &str, ranges: &[u32]) -> (NodeId, NodeId) {
        let parent = fdt.root_id();
        // The upstream side of a translated entry is a plain numeric bus, and this
        // reader requires every width on the chain to be declared.
        set_cells(fdt, parent, "#address-cells", &[2]);
        set_cells(fdt, parent, "#size-cells", &[2]);
        let bus = fdt.add_node(parent, Node::new(name));
        set_strings(fdt, bus, "device_type", &["pci"]);
        set_cells(fdt, bus, "#address-cells", &[3]);
        set_cells(fdt, bus, "#size-cells", &[2]);
        set_cells(fdt, bus, "dma-ranges", ranges);
        let requester = fdt.add_node(bus, Node::new("ethernet@0,0"));
        (bus, requester)
    }

    /// Reads the window set of one requester below `root`.
    fn windows(fdt: &Fdt, requester: NodeId, root: NodeId) -> Result<Option<Vec<Window>>, String> {
        let node = fdt
            .all_nodes()
            .find(|node| node.id() == requester)
            .expect("the requester exists");
        endpoint_dma_windows(node, root, &|_| None)
            .map_err(|error| format!("{error}"))
            .map(|windows| {
                windows.map(|windows| {
                    windows
                        .windows()
                        .iter()
                        .map(|window| {
                            (
                                window.phys_start().as_u64(),
                                window.dma_start().as_u64(),
                                window.len().get(),
                            )
                        })
                        .collect()
                })
            })
    }

    /// Asserts one shape is refused with one rule of this reader.
    fn assert_refused(name: &str, result: Result<Option<Vec<Window>>, String>, expected: &str) {
        match result {
            Err(error) => assert!(
                error.contains(expected),
                "{name}: unexpected error: {error}"
            ),
            Ok(windows) => panic!("{name}: expected a refusal, got {windows:?}"),
        }
    }

    #[test]
    fn tagged_root_windows_are_read_from_the_declared_memory_class() {
        let mut fdt = Fdt::new();
        let (bus32, requester32) = tagged_root(
            &mut fdt,
            "pci-root32",
            &[0x0200_0000, 0, 0x8000_0000, 0, 0x8000_0000, 0, 0x1_0000],
        );
        let (bus64, requester64) = tagged_root(
            &mut fdt,
            "pci-root64",
            &[
                0x0300_0000,
                0x0000_0002,
                0x0000_0000,
                0x0000_0002,
                0x0000_0000,
                0x0,
                0x1000,
            ],
        );

        assert_eq!(
            windows(&fdt, requester32, bus32).unwrap(),
            Some(vec![(0x8000_0000, 0x8000_0000, 0x1_0000)])
        );
        assert_eq!(
            windows(&fdt, requester64, bus64).unwrap(),
            Some(vec![(0x2_0000_0000, 0x2_0000_0000, 0x1000)])
        );
    }

    #[test]
    fn tagged_root_windows_refuse_an_unproven_space_class_or_tag() {
        // Every tag below states something a whole-root memory window cannot carry.
        let cases: &[(&str, &[u32], &str)] = &[
            (
                "pci-io-bus",
                &[0x0100_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
                "declares PCI I/O space",
            ),
            (
                "pci-config-bus",
                &[0x0000_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
                "declares PCI configuration space",
            ),
            (
                "pci-reserved-bus",
                &[0x0600_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
                "sets reserved PCI address bits",
            ),
            (
                "pci-selector-bus",
                &[0x0201_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
                "selects one PCI device or register",
            ),
            (
                "pci-tag-bits-bus",
                &[0x8200_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
                "that state a relocation or aliasing",
            ),
            (
                "pci-high-mid-bus",
                &[0x0200_0000, 0x1, 0x0, 0x0, 0x8000_0000, 0x0, 0x1000],
                "may not need the high 32 bits",
            ),
        ];
        for (name, ranges, expected) in cases {
            let mut fdt = Fdt::new();
            let (bus, requester) = tagged_root(&mut fdt, name, ranges);
            assert_refused(name, windows(&fdt, requester, bus), expected);
        }
    }

    #[test]
    fn tagged_root_windows_refuse_an_unproven_chain() {
        // A PCI bus always uses three address cells and two size cells.
        let mut fdt = Fdt::new();
        let (bus, requester) = tagged_root(
            &mut fdt,
            "pci-width-bus",
            &[0x0200_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
        );
        set_cells(&mut fdt, bus, "#size-cells", &[1]);
        assert_refused(
            "pci-width-bus",
            windows(&fdt, requester, bus),
            "#size-cells declares 1 cells",
        );

        // Linux inherits an ancestor width where this reader applies the DTSpec
        // default, so an implicit width is refused instead of guessed.
        let mut fdt = Fdt::new();
        let parent = fdt.add_node(fdt.root_id(), Node::new("pci-widthless-parent"));
        let bus = fdt.add_node(parent, Node::new("pci-widthless-root"));
        set_strings(&mut fdt, bus, "device_type", &["pci"]);
        set_cells(
            &mut fdt,
            bus,
            "dma-ranges",
            &[0x0200_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
        );
        let requester = fdt.add_node(bus, Node::new("ethernet@0,0"));
        assert_refused(
            "pci-widthless",
            windows(&fdt, requester, bus),
            "does not declare #address-cells",
        );

        // Two tagged buses in one chain need the bridge translation this reader
        // does not model.
        let mut fdt = Fdt::new();
        let (root, _) = tagged_root(
            &mut fdt,
            "pci-bridge-root",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        let bridge = fdt.add_node(root, Node::new("pci-bridge-bus"));
        set_strings(&mut fdt, bridge, "device_type", &["pci"]);
        set_cells(&mut fdt, bridge, "#address-cells", &[3]);
        set_cells(&mut fdt, bridge, "#size-cells", &[2]);
        let requester = fdt.add_node(bridge, Node::new("ethernet@0,0"));
        assert_refused(
            "pci-bridge",
            windows(&fdt, requester, bridge),
            "crosses two tagged PCI buses",
        );

        // A tagged root only describes a requester it directly parents.
        let mut fdt = Fdt::new();
        let (root, _) = tagged_root(
            &mut fdt,
            "pci-remote-root",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        let numeric = fdt.add_node(root, Node::new("numeric-below-pci"));
        set_cells(&mut fdt, numeric, "#address-cells", &[2]);
        set_cells(&mut fdt, numeric, "#size-cells", &[2]);
        let requester = fdt.add_node(numeric, Node::new("ethernet@0,0"));
        assert_refused(
            "pci-remote",
            windows(&fdt, requester, root),
            "only a PCI root that directly parents",
        );

        // A requester-side layer would have to be composed inside the PCI address
        // space, whose parent side the declaration does not describe.
        let mut fdt = Fdt::new();
        let parent = fdt.root_id();
        set_cells(&mut fdt, parent, "#address-cells", &[2]);
        set_cells(&mut fdt, parent, "#size-cells", &[2]);
        let root = fdt.add_node(parent, Node::new("pci-own-root"));
        set_strings(&mut fdt, root, "device_type", &["pci"]);
        set_cells(
            &mut fdt,
            root,
            "dma-ranges",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        let requester = fdt.add_node(root, Node::new("ethernet@0,0"));
        set_cells(&mut fdt, requester, "#address-cells", &[2]);
        set_cells(&mut fdt, requester, "#size-cells", &[2]);
        set_cells(
            &mut fdt,
            requester,
            "dma-ranges",
            &[0, 0x1_0000, 0, 0x2_0000, 0, 0x1000],
        );
        assert_refused(
            "pci-own-layer",
            windows(&fdt, requester, root),
            "declares its own dma-ranges below the tagged PCI root",
        );
    }

    #[test]
    fn tagged_root_windows_require_the_enumerating_root() {
        let mut fdt = Fdt::new();
        let (bus, requester) = tagged_root(
            &mut fdt,
            "pci-root32",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        // A window set is only ever returned for the controller that enumerated the
        // requester, never for a bus that merely looks like its root.
        let other = fdt.root_id();
        assert_refused(
            "pci-root-pin",
            windows(&fdt, requester, other),
            "which is not the controller that enumerated it",
        );
        assert!(windows(&fdt, requester, bus).unwrap().is_some());
    }

    #[test]
    fn root_dma_windows_reads_tagged_root_without_child_node() {
        let mut fdt = Fdt::new();
        let (bus, _) = tagged_root(
            &mut fdt,
            "pci-nodeless-root",
            &[0x0200_0000, 0, 0x8000_0000, 0, 0x4000_0000, 0, 0x2000_0000],
        );
        let root = fdt.all_nodes().find(|node| node.id() == bus).unwrap();
        let resolved = super::root_dma_windows(root, &|_| None)
            .unwrap()
            .expect("tagged root declares a window");
        let facts: Vec<_> = resolved
            .windows()
            .iter()
            .map(|window| {
                (
                    window.dma_start().as_u64(),
                    window.phys_start().as_u64(),
                    window.len().get(),
                )
            })
            .collect();
        assert_eq!(facts, [(0x8000_0000, 0x4000_0000, 0x2000_0000)]);

        let untagged = fdt.all_nodes().find(|node| node.id() == fdt.root_id()).unwrap();
        assert!(super::root_dma_windows(untagged, &|_| None).is_err());
    }
}
