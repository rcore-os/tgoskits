//! Strict ARM I/O Remapping Table (IORT) parser and matcher.
//!
//! Layout and flags follow ARM DEN 0049E.f (matching ACPICA `actbl2.h`) and
//! Linux v6.12 `drivers/acpi/arm64/iort.c`. Raw physical addresses are excluded
//! from error messages and `Debug` output.

use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::fmt;

use super::{
    DmaRemapError, normalize_acpi_path, read_cstr_ascii, read_u8, read_u16, read_u32, read_u64,
};
use crate::probe::OnProbeError;

const IORT_HEADER_LEN: usize = 48;
const NODE_HEADER_LEN: usize = 16;
const ID_MAP_LEN: usize = 20;

const NODE_ITS_GROUP: u8 = 0x00;
const NODE_NAMED_COMPONENT: u8 = 0x01;
const NODE_PCI_ROOT_COMPLEX: u8 = 0x02;
const NODE_SMMU: u8 = 0x03;
const NODE_SMMU_V3: u8 = 0x04;
const NODE_PMCG: u8 = 0x05;
const NODE_RMR: u8 = 0x06;
const NODE_IWB: u8 = 0x07;

const ID_MAP_SINGLE: u32 = 1;
const MEM_COHERENT: u32 = 1;
const MEM_HINTS_MASK: u8 = 0x0f;
const MEM_FLAGS_MASK: u8 = 0x07;
const NC_FLAGS_MASK: u32 = 0x3f;

const SMMU_V3_COHACC_OVERRIDE: u32 = 1 << 0;
const SMMU_V3_HTTU_SHIFT: u32 = 1;
const SMMU_V3_PXM_VALID: u32 = 1 << 3;
const SMMU_V3_DEVICEID_VALID: u32 = 1 << 4;
const SMMU_V3_FLAGS_MASK: u32 = 0x1f;

pub(super) const SMMU_V3_GENERIC_MODEL: u32 = 0;
pub(super) const SMMU_V3_MMIO_SIZE: u64 = 0x2_0000;
const PAGE_MASK: u64 = 0xfff;

const ITS_MIN_LEN: usize = 20;
const NC_MIN_LEN: usize = 30;
const NC_NAME_OFF: usize = 29;
const RC_REV0_MIN_LEN: usize = 32;
const RC_REV1_MIN_LEN: usize = 36;
const SMMU_MIN_LEN: usize = 60;
const SMMU_V3_MIN_LEN: usize = 68;
const PMCG_REV0_MIN_LEN: usize = 32;
const PMCG_REV1_MIN_LEN: usize = 40;
const RMR_MIN_LEN: usize = 28;
const IWB_MIN_LEN: usize = 27;

/// Parsed and validated ARM IORT table.
#[derive(Debug, Default)]
pub(super) struct IortTable {
    nodes: Vec<IortNode>,
    offset_to_index: BTreeMap<u32, usize>,
    pci_segments: BTreeMap<u32, usize>,
    named_components: BTreeMap<String, usize>,
}

#[derive(Debug)]
struct IortNode {
    offset: u32,
    kind: NodeKind,
    mappings: Vec<IdMapping>,
}

enum NodeKind {
    ItsGroup,
    NamedComponent {
        coherent_dma: bool,
        address_bits: Option<u8>,
    },
    PciRootComplex {
        coherent_dma: bool,
        address_bits: Option<u8>,
    },
    SmmuV1V2 {
        base_address: u64,
        model: u32,
        coherent_walk: bool,
    },
    SmmuV3 {
        base_address: u64,
        model: u32,
        coherent_walk: bool,
    },
    Pmcg {
        node_reference: u32,
    },
    Rmr,
    Iwb,
}

impl fmt::Debug for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItsGroup => f.write_str("ItsGroup"),
            Self::NamedComponent {
                coherent_dma,
                address_bits,
            } => f
                .debug_struct("NamedComponent")
                .field("coherent_dma", coherent_dma)
                .field("address_bits", address_bits)
                .finish(),
            Self::PciRootComplex {
                coherent_dma,
                address_bits,
            } => f
                .debug_struct("PciRootComplex")
                .field("coherent_dma", coherent_dma)
                .field("address_bits", address_bits)
                .finish(),
            Self::SmmuV1V2 {
                model,
                coherent_walk,
                ..
            } => f
                .debug_struct("SmmuV1V2")
                .field("model", model)
                .field("coherent_walk", coherent_walk)
                .finish(),
            Self::SmmuV3 {
                model,
                coherent_walk,
                ..
            } => f
                .debug_struct("SmmuV3")
                .field("model", model)
                .field("coherent_walk", coherent_walk)
                .finish(),
            Self::Pmcg { .. } => f.write_str("Pmcg"),
            Self::Rmr => f.write_str("Rmr"),
            Self::Iwb => f.write_str("Iwb"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct IdMapping {
    input_base: u32,
    id_count: u32,
    output_base: u32,
    output_reference: u32,
    single_mapping: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IortSmmuKind {
    SmmuV1V2,
    SmmuV3,
}

/// Matched ARM IORT SMMU route facts (address redacted from `Debug`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct IortMatch {
    pub(super) smmu_kind: IortSmmuKind,
    pub(super) model: u32,
    pub(super) base_address: u64,
    pub(super) output_id: u32,
    pub(super) coherent_walk: bool,
    pub(super) coherent_dma: bool,
    pub(super) address_bits: Option<u8>,
}

impl fmt::Debug for IortMatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IortMatch")
            .field("smmu_kind", &self.smmu_kind)
            .field("model", &self.model)
            .field("output_id", &self.output_id)
            .field("coherent_walk", &self.coherent_walk)
            .field("coherent_dma", &self.coherent_dma)
            .field("address_bits", &self.address_bits)
            .finish()
    }
}

impl IortTable {
    /// Enabling an SMMU changes the fate of *all* its streams. The current
    /// stage-1 backend cannot preserve RMRs or attach non-PCI requesters.
    pub(super) fn pci_controller(&self) -> Result<Option<u64>, OnProbeError> {
        let mut selected = None;
        for &index in self.pci_segments.values() {
            let root = &self.nodes[index];
            for mapping in &root.mappings {
                // Reference validation ran before the table was published.
                let target = &self.nodes[self.offset_to_index[&mapping.output_reference]];
                let NodeKind::SmmuV3 {
                    base_address,
                    model,
                    ..
                } = target.kind
                else {
                    continue;
                };
                if model != SMMU_V3_GENERIC_MODEL
                    || !matches!(
                        root.kind,
                        NodeKind::PciRootComplex {
                            address_bits: Some(1..=64),
                            ..
                        }
                    )
                    || selected.is_some_and(|prev| prev != (target.offset, base_address))
                {
                    return Err(OnProbeError::Unsupported(
                        "expected one generic PCI SMMUv3 with a known address limit",
                    ));
                }
                selected = Some((target.offset, base_address));
            }
        }
        let Some((offset, base)) = selected else {
            return Ok(None);
        };
        if self.nodes.iter().any(|node| {
            !matches!(node.kind, NodeKind::PciRootComplex { .. })
                && node
                    .mappings
                    .iter()
                    .any(|map| map.output_reference == offset)
        }) {
            return Err(OnProbeError::Unsupported(
                "PCI SMMUv3 shares non-PCI streams or reserved memory mappings",
            ));
        }
        Ok(Some(base))
    }

    pub(super) fn pci_root(&self, segment: u16) -> Option<(bool, Option<u8>)> {
        let index = *self.pci_segments.get(&u32::from(segment))?;
        let NodeKind::PciRootComplex {
            coherent_dma,
            address_bits,
        } = self.nodes[index].kind
        else {
            return None;
        };
        Some((coherent_dma, address_bits))
    }

    /// Matches a PCI requester `(segment, rid)` against `PCI_ROOT_COMPLEX` nodes.
    pub(super) fn match_pci(
        &self,
        segment: u16,
        rid: u16,
    ) -> Result<Option<IortMatch>, DmaRemapError> {
        let Some(&idx) = self.pci_segments.get(&u32::from(segment)) else {
            return Ok(None);
        };
        let node = &self.nodes[idx];
        let NodeKind::PciRootComplex {
            coherent_dma,
            address_bits,
        } = node.kind
        else {
            return Err(DmaRemapError::new(
                "IORT",
                "internal",
                "PCI segment index does not reference root complex",
            ));
        };
        self.match_mappings(
            &node.mappings,
            Some(u32::from(rid)),
            coherent_dma,
            address_bits,
        )
    }

    /// Matches a normalized ACPI namespace path against `NAMED_COMPONENT` nodes.
    pub(super) fn match_device(&self, path: &str) -> Result<Option<IortMatch>, DmaRemapError> {
        let Some(&idx) = self.named_components.get(path) else {
            return Ok(None);
        };
        let node = &self.nodes[idx];
        let NodeKind::NamedComponent {
            coherent_dma,
            address_bits,
        } = node.kind
        else {
            return Err(DmaRemapError::new(
                "IORT",
                "internal",
                "component index does not reference named component",
            ));
        };
        self.match_mappings(&node.mappings, None, coherent_dma, address_bits)
    }

    fn match_mappings(
        &self,
        mappings: &[IdMapping],
        input_id: Option<u32>,
        coherent_dma: bool,
        address_bits: Option<u8>,
    ) -> Result<Option<IortMatch>, DmaRemapError> {
        let mut matched = None;
        for &mapping in mappings {
            let output_id = match input_id {
                Some(id) => {
                    let Some(out) = map_id(mapping, id) else {
                        continue;
                    };
                    out
                }
                None => mapping.output_base,
            };
            let target = self.resolve_node(mapping.output_reference)?;
            let Some(candidate) = smmu_match(target, output_id, coherent_dma, address_bits)? else {
                continue;
            };
            if matched.is_some() {
                return Err(DmaRemapError::new(
                    "IORT",
                    "conflict",
                    "requester matches multiple SMMU mappings",
                ));
            }
            matched = Some(candidate);
        }
        Ok(matched)
    }

    fn resolve_node(&self, reference: u32) -> Result<&IortNode, DmaRemapError> {
        let &idx = self
            .offset_to_index
            .get(&reference)
            .ok_or_else(|| DmaRemapError::new("IORT", "reference", "dangling node reference"))?;
        Ok(&self.nodes[idx])
    }
}

/// Parses and validates an IORT table directly from its borrowed slice.
pub(super) fn parse_iort(bytes: &[u8]) -> Result<IortTable, DmaRemapError> {
    if bytes.len() < IORT_HEADER_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "table shorter than IORT header",
        ));
    }
    let node_count = usize::try_from(read_u32("IORT", bytes, 36)?)
        .map_err(|_| DmaRemapError::new("IORT", "bounds", "node count overflow"))?;
    let node_offset = usize::try_from(read_u32("IORT", bytes, 40)?)
        .map_err(|_| DmaRemapError::new("IORT", "bounds", "node offset overflow"))?;
    if node_count > 0
        && (node_offset < IORT_HEADER_LEN || node_offset >= bytes.len() || node_offset % 4 != 0)
    {
        return Err(DmaRemapError::new(
            "IORT",
            "bounds",
            "invalid node array offset",
        ));
    }

    let mut table = IortTable::default();
    let mut cursor = node_offset;
    for _ in 0..node_count {
        let (node, node_len) = parse_node(bytes, cursor, &mut table)?;
        let idx = table.nodes.len();
        table.offset_to_index.insert(node.offset, idx);
        table.nodes.push(node);
        cursor += node_len;
    }

    validate_references(&table)?;
    Ok(table)
}

fn parse_node(
    bytes: &[u8],
    offset: usize,
    table: &mut IortTable,
) -> Result<(IortNode, usize), DmaRemapError> {
    if offset % 4 != 0 {
        return Err(DmaRemapError::new(
            "IORT",
            "alignment",
            "node is not 4-byte aligned",
        ));
    }
    if bytes.len().saturating_sub(offset) < NODE_HEADER_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "node header truncated",
        ));
    }
    let node_type = read_u8("IORT", bytes, offset)?;
    let node_len = usize::from(read_u16("IORT", bytes, offset + 1)?);
    let revision = read_u8("IORT", bytes, offset + 3)?;
    let map_count = read_u32("IORT", bytes, offset + 8)?;
    let map_off = read_u32("IORT", bytes, offset + 12)?;
    let end = offset
        .checked_add(node_len)
        .filter(|&end| node_len >= NODE_HEADER_LEN && end <= bytes.len())
        .ok_or_else(|| DmaRemapError::new("IORT", "bounds", "invalid node length"))?;
    let node_off_u32 = u32::try_from(offset)
        .map_err(|_| DmaRemapError::new("IORT", "bounds", "node offset exceeds u32"))?;

    let map_start = checked_mappings_start(node_len, map_count, map_off)?;
    let kind = match node_type {
        NODE_ITS_GROUP => parse_its_group(bytes, offset, node_len, map_count)?,
        NODE_NAMED_COMPONENT => parse_named_component(bytes, offset, node_len, map_start, table)?,
        NODE_PCI_ROOT_COMPLEX => {
            parse_root_complex(bytes, offset, revision, node_len, map_start, table)?
        }
        NODE_SMMU => parse_smmu_v1v2(bytes, offset, node_len, map_start)?,
        NODE_SMMU_V3 => parse_smmu_v3(bytes, offset, revision, node_len, map_start, map_count)?,
        NODE_PMCG => parse_pmcg(bytes, offset, revision, node_len, map_start)?,
        NODE_RMR => parse_rmr(bytes, offset, node_len, map_start)?,
        NODE_IWB => parse_iwb(bytes, offset, node_len, map_start)?,
        _ => {
            return Err(DmaRemapError::new(
                "IORT",
                "unknown",
                "unknown IORT node type",
            ));
        }
    };
    let mappings = parse_id_mappings(bytes, offset, end, node_type, map_count, map_off)?;
    Ok((
        IortNode {
            offset: node_off_u32,
            kind,
            mappings,
        },
        node_len,
    ))
}

fn parse_its_group(
    bytes: &[u8],
    offset: usize,
    node_len: usize,
    map_count: u32,
) -> Result<NodeKind, DmaRemapError> {
    if node_len < ITS_MIN_LEN || map_count != 0 {
        return Err(DmaRemapError::new(
            "IORT",
            "field",
            "invalid ITS Group length or mapping count",
        ));
    }
    let count = usize::try_from(read_u32("IORT", bytes, offset + 16)?)
        .map_err(|_| DmaRemapError::new("IORT", "bounds", "ITS count overflow"))?;
    let array_len = count
        .checked_mul(4)
        .ok_or_else(|| DmaRemapError::new("IORT", "bounds", "ITS array overflow"))?;
    if ITS_MIN_LEN
        .checked_add(array_len)
        .is_none_or(|n| n > node_len)
    {
        return Err(DmaRemapError::new(
            "IORT",
            "bounds",
            "ITS identifier array out of node bounds",
        ));
    }
    Ok(NodeKind::ItsGroup)
}

fn parse_named_component(
    bytes: &[u8],
    offset: usize,
    node_len: usize,
    map_start: usize,
    table: &mut IortTable,
) -> Result<NodeKind, DmaRemapError> {
    if node_len < NC_MIN_LEN || map_start < NC_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "Named Component truncated or overlaps mappings",
        ));
    }
    if read_u32("IORT", bytes, offset + 16)? & !NC_FLAGS_MASK != 0 {
        return Err(DmaRemapError::new(
            "IORT",
            "flags",
            "Named Component reserved flag set",
        ));
    }
    let coherent_dma = parse_memory_properties(bytes, offset + 20)?;
    let limit = read_u8("IORT", bytes, offset + 28)?;
    let (raw_name, _) = read_cstr_ascii("IORT", bytes, offset + NC_NAME_OFF, offset + map_start)?;
    let normalized = normalize_acpi_path(raw_name)
        .map_err(|_| DmaRemapError::new("IORT", "string", "invalid Named Component path"))?;
    if table.named_components.contains_key(&normalized) {
        return Err(DmaRemapError::new(
            "IORT",
            "duplicate",
            "duplicate Named Component path",
        ));
    }
    table.named_components.insert(normalized, table.nodes.len());
    Ok(NodeKind::NamedComponent {
        coherent_dma,
        address_bits: (limit != 0).then_some(limit),
    })
}

fn parse_root_complex(
    bytes: &[u8],
    offset: usize,
    revision: u8,
    node_len: usize,
    map_start: usize,
    table: &mut IortTable,
) -> Result<NodeKind, DmaRemapError> {
    let min_len = if revision == 0 {
        RC_REV0_MIN_LEN
    } else {
        RC_REV1_MIN_LEN
    };
    if node_len < min_len || map_start < min_len {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "PCI Root Complex truncated or overlaps mappings",
        ));
    }
    let coherent_dma = parse_memory_properties(bytes, offset + 16)?;
    let segment = read_u32("IORT", bytes, offset + 28)?;
    let address_bits = if revision >= 1 {
        Some(read_u8("IORT", bytes, offset + 32)?)
    } else {
        None
    };
    if table.pci_segments.contains_key(&segment) {
        return Err(DmaRemapError::new(
            "IORT",
            "duplicate",
            "duplicate PCI Root Complex segment",
        ));
    }
    table.pci_segments.insert(segment, table.nodes.len());
    Ok(NodeKind::PciRootComplex {
        coherent_dma,
        address_bits,
    })
}

fn parse_smmu_v1v2(
    bytes: &[u8],
    offset: usize,
    node_len: usize,
    map_start: usize,
) -> Result<NodeKind, DmaRemapError> {
    if node_len < SMMU_MIN_LEN || map_start < SMMU_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "SMMUv1/v2 truncated or overlaps mappings",
        ));
    }
    let base_address = read_u64("IORT", bytes, offset + 16)?;
    let span = read_u64("IORT", bytes, offset + 24)?;
    let model = read_u32("IORT", bytes, offset + 32)?;
    let flags = read_u32("IORT", bytes, offset + 36)?;
    if base_address == 0 || span == 0 || model > 5 {
        return Err(DmaRemapError::new(
            "IORT",
            "field",
            "invalid SMMUv1/v2 base, span, or model",
        ));
    }
    let gsi_off = read_u32("IORT", bytes, offset + 40)?;
    if gsi_off != 0 {
        validate_subarray(SMMU_MIN_LEN, map_start, gsi_off, 1, 16)?;
    }
    validate_subarray(
        SMMU_MIN_LEN,
        map_start,
        read_u32("IORT", bytes, offset + 48)?,
        read_u32("IORT", bytes, offset + 44)?,
        8,
    )?;
    validate_subarray(
        SMMU_MIN_LEN,
        map_start,
        read_u32("IORT", bytes, offset + 56)?,
        read_u32("IORT", bytes, offset + 52)?,
        8,
    )?;
    Ok(NodeKind::SmmuV1V2 {
        base_address,
        model,
        coherent_walk: flags & (1 << 1) != 0,
    })
}

fn parse_smmu_v3(
    bytes: &[u8],
    offset: usize,
    revision: u8,
    node_len: usize,
    map_start: usize,
    map_count: u32,
) -> Result<NodeKind, DmaRemapError> {
    if node_len < SMMU_V3_MIN_LEN || map_start < SMMU_V3_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "SMMUv3 truncated or overlaps mappings",
        ));
    }
    let base_address = read_u64("IORT", bytes, offset + 16)?;
    let flags = read_u32("IORT", bytes, offset + 24)?;
    let model = read_u32("IORT", bytes, offset + 40)?;
    if base_address == 0
        || base_address & PAGE_MASK != 0
        || base_address.checked_add(SMMU_V3_MMIO_SIZE).is_none()
    {
        return Err(DmaRemapError::new(
            "IORT",
            "alignment",
            "SMMUv3 register window must be non-zero, 4K-aligned, and non-overflowing",
        ));
    }
    if model > 2 {
        return Err(DmaRemapError::new("IORT", "field", "unknown SMMUv3 model"));
    }
    if flags & !SMMU_V3_FLAGS_MASK != 0 || (flags >> SMMU_V3_HTTU_SHIFT) & 3 == 3 {
        return Err(DmaRemapError::new(
            "IORT",
            "flags",
            "invalid or reserved SMMUv3 flags",
        ));
    }
    if revision == 0 && flags & (SMMU_V3_PXM_VALID | SMMU_V3_DEVICEID_VALID) != 0 {
        return Err(DmaRemapError::new(
            "IORT",
            "flags",
            "rev 0 SMMUv3 cannot set PXM_VALID or DEVICEID_VALID",
        ));
    }
    if revision >= 1
        && flags & SMMU_V3_DEVICEID_VALID != 0
        && read_u32("IORT", bytes, offset + 64)? >= map_count
    {
        return Err(DmaRemapError::new(
            "IORT",
            "reference",
            "SMMUv3 DeviceID mapping index out of range",
        ));
    }
    Ok(NodeKind::SmmuV3 {
        base_address,
        model,
        coherent_walk: flags & SMMU_V3_COHACC_OVERRIDE != 0,
    })
}

fn parse_pmcg(
    bytes: &[u8],
    offset: usize,
    revision: u8,
    node_len: usize,
    map_start: usize,
) -> Result<NodeKind, DmaRemapError> {
    let min_len = if revision == 0 {
        PMCG_REV0_MIN_LEN
    } else {
        PMCG_REV1_MIN_LEN
    };
    if node_len < min_len || map_start < min_len {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "PMCG truncated or overlaps mappings",
        ));
    }
    Ok(NodeKind::Pmcg {
        node_reference: read_u32("IORT", bytes, offset + 28)?,
    })
}

fn parse_rmr(
    bytes: &[u8],
    offset: usize,
    node_len: usize,
    map_start: usize,
) -> Result<NodeKind, DmaRemapError> {
    if node_len < RMR_MIN_LEN || map_start < RMR_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "RMR truncated or overlaps mappings",
        ));
    }
    validate_subarray(
        RMR_MIN_LEN,
        map_start,
        read_u32("IORT", bytes, offset + 24)?,
        read_u32("IORT", bytes, offset + 20)?,
        20,
    )?;
    Ok(NodeKind::Rmr)
}

fn parse_iwb(
    bytes: &[u8],
    offset: usize,
    node_len: usize,
    map_start: usize,
) -> Result<NodeKind, DmaRemapError> {
    if node_len < IWB_MIN_LEN || map_start < IWB_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            "truncated",
            "IWB truncated or overlaps mappings",
        ));
    }
    let _ = read_cstr_ascii("IORT", bytes, offset + 26, offset + map_start)?;
    Ok(NodeKind::Iwb)
}

fn parse_memory_properties(bytes: &[u8], offset: usize) -> Result<bool, DmaRemapError> {
    let cache_coherency = read_u32("IORT", bytes, offset)?;
    if cache_coherency > MEM_COHERENT {
        return Err(DmaRemapError::new(
            "IORT",
            "field",
            "invalid MemoryProperties CacheCoherency value",
        ));
    }
    let hints = read_u8("IORT", bytes, offset + 4)?;
    let mem_flags = read_u8("IORT", bytes, offset + 7)?;
    if hints & !MEM_HINTS_MASK != 0 || mem_flags & !MEM_FLAGS_MASK != 0 {
        return Err(DmaRemapError::new(
            "IORT",
            "flags",
            "reserved bits set in MemoryProperties",
        ));
    }
    Ok(cache_coherency == MEM_COHERENT)
}

fn checked_mappings_start(
    node_len: usize,
    map_count: u32,
    map_off: u32,
) -> Result<usize, DmaRemapError> {
    if map_count == 0 {
        return Ok(node_len);
    }
    let start = usize::try_from(map_off)
        .map_err(|_| DmaRemapError::new("IORT", "bounds", "mapping offset overflow"))?;
    let bytes_len = usize::try_from(map_count)
        .ok()
        .and_then(|c| c.checked_mul(ID_MAP_LEN))
        .ok_or_else(|| DmaRemapError::new("IORT", "bounds", "ID mapping array overflow"))?;
    if start < NODE_HEADER_LEN
        || start % 4 != 0
        || start.checked_add(bytes_len).is_none_or(|e| e > node_len)
    {
        return Err(DmaRemapError::new(
            "IORT",
            "bounds",
            "ID mapping array out of node bounds or unaligned",
        ));
    }
    Ok(start)
}

fn validate_subarray(
    min_off: usize,
    limit: usize,
    sub_off: u32,
    count: u32,
    elem_len: usize,
) -> Result<(), DmaRemapError> {
    if count == 0 {
        return Ok(());
    }
    let start = usize::try_from(sub_off)
        .map_err(|_| DmaRemapError::new("IORT", "bounds", "subarray offset overflow"))?;
    let len = usize::try_from(count)
        .ok()
        .and_then(|c| c.checked_mul(elem_len))
        .ok_or_else(|| DmaRemapError::new("IORT", "bounds", "subarray length overflow"))?;
    if start < min_off || start.checked_add(len).is_none_or(|e| e > limit) {
        return Err(DmaRemapError::new(
            "IORT",
            "bounds",
            "subarray out of node bounds",
        ));
    }
    Ok(())
}

fn parse_id_mappings(
    bytes: &[u8],
    node_offset: usize,
    node_end: usize,
    node_type: u8,
    map_count: u32,
    map_off: u32,
) -> Result<Vec<IdMapping>, DmaRemapError> {
    let mut mappings = Vec::with_capacity(map_count as usize);
    for idx in 0..map_count {
        let entry = node_offset + map_off as usize + (idx as usize) * ID_MAP_LEN;
        if entry + ID_MAP_LEN > node_end {
            return Err(DmaRemapError::new(
                "IORT",
                "bounds",
                "ID mapping extends past node end",
            ));
        }
        let input_base = read_u32("IORT", bytes, entry)?;
        let id_count = read_u32("IORT", bytes, entry + 4)?;
        let output_base = read_u32("IORT", bytes, entry + 8)?;
        let output_reference = read_u32("IORT", bytes, entry + 12)?;
        let single_mapping = read_u32("IORT", bytes, entry + 16)? & ID_MAP_SINGLE != 0;
        if single_mapping {
            if !matches!(
                node_type,
                NODE_NAMED_COMPONENT | NODE_PCI_ROOT_COMPLEX | NODE_IWB
            ) {
                return Err(DmaRemapError::new(
                    "IORT",
                    "flags",
                    "SINGLE_MAPPING invalid on this node type",
                ));
            }
        } else if input_base.checked_add(id_count).is_none()
            || output_base.checked_add(id_count).is_none()
        {
            return Err(DmaRemapError::new(
                "IORT",
                "overflow",
                "ID mapping range overflows u32",
            ));
        }
        mappings.push(IdMapping {
            input_base,
            id_count,
            output_base,
            output_reference,
            single_mapping,
        });
    }
    Ok(mappings)
}

fn validate_references(table: &IortTable) -> Result<(), DmaRemapError> {
    for node in &table.nodes {
        for mapping in &node.mappings {
            if mapping.output_reference == node.offset {
                return Err(DmaRemapError::new(
                    "IORT",
                    "reference",
                    "ID mapping references its own node",
                ));
            }
            let _ = table.resolve_node(mapping.output_reference)?;
        }
        if let NodeKind::Pmcg { node_reference } = node.kind {
            if node_reference == node.offset {
                return Err(DmaRemapError::new(
                    "IORT",
                    "reference",
                    "PMCG references its own node",
                ));
            }
            let _ = table.resolve_node(node_reference)?;
        }
    }
    Ok(())
}

fn map_id(mapping: IdMapping, input_id: u32) -> Option<u32> {
    if mapping.single_mapping {
        return Some(mapping.output_base);
    }
    let end = mapping.input_base.checked_add(mapping.id_count)?;
    (mapping.input_base..=end).contains(&input_id).then(|| {
        mapping
            .output_base
            .checked_add(input_id - mapping.input_base)
    })?
}

fn smmu_match(
    target: &IortNode,
    output_id: u32,
    coherent_dma: bool,
    address_bits: Option<u8>,
) -> Result<Option<IortMatch>, DmaRemapError> {
    match target.kind {
        NodeKind::ItsGroup => Ok(None),
        NodeKind::SmmuV1V2 {
            base_address,
            model,
            coherent_walk,
        } => Ok(Some(IortMatch {
            smmu_kind: IortSmmuKind::SmmuV1V2,
            model,
            base_address,
            output_id,
            coherent_walk,
            coherent_dma,
            address_bits,
        })),
        NodeKind::SmmuV3 {
            base_address,
            model,
            coherent_walk,
        } => Ok(Some(IortMatch {
            smmu_kind: IortSmmuKind::SmmuV3,
            model,
            base_address,
            output_id,
            coherent_walk,
            coherent_dma,
            address_bits,
        })),
        _ => Err(DmaRemapError::new(
            "IORT",
            "reference",
            "unsupported ID mapping target node type",
        )),
    }
}
