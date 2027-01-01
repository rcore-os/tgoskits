//! Strict ARM I/O Remapping Table (IORT) parser and matcher.
//!
//! Layout and ID-mapping rules follow ARM DEN 0049E.f (aligned with the
//! repository's ACPICA `actbl2.h` definitions) and Linux v6.12
//! `drivers/acpi/arm64/iort.c`, without ignoring malformed entries.

use alloc::{collections::BTreeMap, format, string::String, vec::Vec};

use super::{
    DmaRemapError, normalize_acpi_path, read_nul_terminated_ascii, read_u8, read_u16, read_u32,
    read_u64,
};

const IORT_HEADER_LEN: usize = 48;
const IORT_NODE_HEADER_LEN: usize = 16;
const IORT_ID_MAPPING_LEN: usize = 20;

const NODE_ITS_GROUP: u8 = 0x00;
const NODE_NAMED_COMPONENT: u8 = 0x01;
const NODE_PCI_ROOT_COMPLEX: u8 = 0x02;
const NODE_SMMU: u8 = 0x03;
const NODE_SMMU_V3: u8 = 0x04;
const NODE_PMCG: u8 = 0x05;
const NODE_RMR: u8 = 0x06;
const NODE_IWB: u8 = 0x07;

const ID_MAPPING_FLAG_SINGLE: u32 = 1;
const SMMU_V3_FLAG_DEVICEID_VALID: u32 = 1 << 4;

const ITS_GROUP_MIN_LEN: usize = 20;
const NAMED_COMPONENT_MIN_LEN: usize = 30;
const NAMED_COMPONENT_NAME_OFFSET: usize = 29;
const ROOT_COMPLEX_REV0_MIN_LEN: usize = 32;
const ROOT_COMPLEX_REV1_MIN_LEN: usize = 36;
const SMMU_MIN_LEN: usize = 60;
const SMMU_GSI_LEN: usize = 16;
const SMMU_INTERRUPT_LEN: usize = 8;
const SMMU_MAX_MODEL: u32 = 5;
const SMMU_V3_MIN_LEN: usize = 68;
const SMMU_V3_MAX_MODEL: u32 = 2;
const PMCG_REV0_MIN_LEN: usize = 32;
const PMCG_REV1_MIN_LEN: usize = 40;
const RMR_MIN_LEN: usize = 28;
const RMR_DESC_LEN: usize = 20;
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
    kind: IortNodeKind,
    mappings: Vec<IortIdMapping>,
}

#[derive(Debug)]
enum IortNodeKind {
    ItsGroup,
    NamedComponent {
        memory_properties: u64,
        memory_address_limit: u8,
    },
    PciRootComplex {
        memory_properties: u64,
        memory_address_limit: u8,
    },
    SmmuV1V2 {
        base_address: u64,
        model: u32,
        flags: u32,
    },
    SmmuV3 {
        base_address: u64,
        model: u32,
        flags: u32,
    },
    Pmcg {
        node_reference: u32,
    },
    Rmr,
    Iwb,
}

#[derive(Debug, Clone, Copy)]
struct IortIdMapping {
    offset: usize,
    input_base: u32,
    id_count: u32,
    output_base: u32,
    output_reference: u32,
    single_mapping: bool,
}

/// Translation controller architecture referenced by an IORT ID mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IortSmmuKind {
    SmmuV1V2,
    SmmuV3,
}

/// Matched ARM IORT SMMU facts returned for backend handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IortMatch {
    /// SMMU architecture (v1/v2 or v3).
    pub(crate) smmu_kind: IortSmmuKind,
    /// Byte offset of the target SMMU node inside the IORT table.
    pub(crate) node_offset: u32,
    /// Hardware implementation model value from the SMMU node.
    pub(crate) model: u32,
    /// Physical MMIO base address of the SMMU control registers.
    pub(crate) base_address: u64,
    /// Raw SMMU node flags field.
    pub(crate) smmu_flags: u32,
    /// Output StreamID (base value for multi-ID named component mappings).
    pub(crate) output_id: u32,
    /// IORT `IdCount` value (span minus one).
    pub(crate) id_count: u32,
    /// True when the requester matched a `SINGLE_MAPPING` entry.
    pub(crate) single_mapping: bool,
    /// Requester node `MemoryProperties` (coherency, hints, flags).
    pub(crate) memory_properties: u64,
    /// Requester node `MemoryAddressLimit` in bits (0 when absent on rev 0 RC).
    pub(crate) memory_address_limit: u8,
}

impl IortTable {
    /// Matches a PCI requester `(segment, rid)` against `PCI_ROOT_COMPLEX` nodes.
    pub(super) fn match_pci(&self, segment: u16, rid: u16) -> Result<Option<IortMatch>, DmaRemapError> {
        let Some(&node_idx) = self.pci_segments.get(&u32::from(segment)) else {
            return Ok(None);
        };
        let node = &self.nodes[node_idx];
        let IortNodeKind::PciRootComplex {
            memory_properties,
            memory_address_limit,
        } = node.kind
        else {
            return Err(DmaRemapError::new(
                "IORT",
                Some(node.offset as usize),
                "internal PCI segment index does not point to a root complex node",
            ));
        };

        let rid_u32 = u32::from(rid);
        let mut matched: Option<IortMatch> = None;
        for mapping in &node.mappings {
            let Some(output_id) = map_id(*mapping, rid_u32) else {
                continue;
            };
            let target = self.resolve_node(mapping.output_reference, mapping.offset)?;
            let Some(candidate) = smmu_match_for_target(
                target,
                *mapping,
                output_id,
                memory_properties,
                memory_address_limit,
            )?
            else {
                continue;
            };
            if matched.is_some() {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(mapping.offset),
                    format!("PCI segment {segment} RID {rid:#06x} matches multiple SMMU mappings"),
                ));
            }
            matched = Some(candidate);
        }
        Ok(matched)
    }

    /// Matches a normalized absolute ACPI namespace path against `NAMED_COMPONENT` nodes.
    pub(super) fn match_device(
        &self,
        normalized_path: &str,
    ) -> Result<Option<IortMatch>, DmaRemapError> {
        let Some(&node_idx) = self.named_components.get(normalized_path) else {
            return Ok(None);
        };
        let node = &self.nodes[node_idx];
        let IortNodeKind::NamedComponent {
            memory_properties,
            memory_address_limit,
        } = node.kind
        else {
            return Err(DmaRemapError::new(
                "IORT",
                Some(node.offset as usize),
                "internal named component index does not point to a named component node",
            ));
        };

        let mut matched: Option<IortMatch> = None;
        for mapping in &node.mappings {
            let target = self.resolve_node(mapping.output_reference, mapping.offset)?;
            let Some(candidate) = smmu_match_for_target(
                target,
                *mapping,
                mapping.output_base,
                memory_properties,
                memory_address_limit,
            )?
            else {
                continue;
            };
            if matched.is_some() {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(mapping.offset),
                    format!("ACPI device {normalized_path} matches multiple SMMU mappings"),
                ));
            }
            matched = Some(candidate);
        }
        Ok(matched)
    }

    fn resolve_node(
        &self,
        reference: u32,
        from_offset: usize,
    ) -> Result<&IortNode, DmaRemapError> {
        let Some(&idx) = self.offset_to_index.get(&reference) else {
            return Err(DmaRemapError::new(
                "IORT",
                Some(from_offset),
                format!("output reference {reference:#x} does not point to any IORT node"),
            ));
        };
        Ok(&self.nodes[idx])
    }
}

/// Parses and validates an entire IORT table byte slice.
pub(super) fn parse_iort(bytes: &[u8]) -> Result<IortTable, DmaRemapError> {
    if bytes.len() < IORT_HEADER_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            Some(0),
            format!(
                "table length {} is shorter than IORT header ({IORT_HEADER_LEN})",
                bytes.len()
            ),
        ));
    }

    let node_count = usize::try_from(read_u32("IORT", bytes, 36)?)
        .map_err(|_| DmaRemapError::new("IORT", Some(36), "node count exceeds address space"))?;
    let node_offset = usize::try_from(read_u32("IORT", bytes, 40)?)
        .map_err(|_| DmaRemapError::new("IORT", Some(40), "node offset exceeds address space"))?;
    if node_count > 0 && (node_offset < IORT_HEADER_LEN || node_offset >= bytes.len() || node_offset % 4 != 0)
    {
        return Err(DmaRemapError::new(
            "IORT",
            Some(40),
            format!("invalid IORT node array offset {node_offset:#x}"),
        ));
    }

    let mut table = IortTable::default();
    let mut cursor = node_offset;
    for _ in 0..node_count {
        let node = parse_node(bytes, cursor, &mut table)?;
        let node_len = usize::from(read_u16("IORT", bytes, cursor + 1)?);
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
) -> Result<IortNode, DmaRemapError> {
    if offset % 4 != 0 {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset),
            "IORT node is not 4-byte aligned",
        ));
    }
    if bytes.len().saturating_sub(offset) < IORT_NODE_HEADER_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset),
            "IORT node header is truncated",
        ));
    }
    let node_type = read_u8("IORT", bytes, offset)?;
    let node_len = usize::from(read_u16("IORT", bytes, offset + 1)?);
    let revision = read_u8("IORT", bytes, offset + 3)?;
    let mapping_count = read_u32("IORT", bytes, offset + 8)?;
    let mapping_offset = read_u32("IORT", bytes, offset + 12)?;
    if node_len < IORT_NODE_HEADER_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset),
            format!("IORT node type {node_type} length {node_len} is shorter than header"),
        ));
    }
    let end = offset
        .checked_add(node_len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| {
            DmaRemapError::new(
                "IORT",
                Some(offset),
                format!("IORT node type {node_type} length {node_len} extends past table end"),
            )
        })?;
    let node_offset_u32 = u32::try_from(offset)
        .map_err(|_| DmaRemapError::new("IORT", Some(offset), "node offset exceeds u32"))?;

    let (fixed_min, mappings_start) =
        checked_mappings_start(offset, node_len, mapping_count, mapping_offset)?;
    let kind = match node_type {
        NODE_ITS_GROUP => {
            if node_len < ITS_GROUP_MIN_LEN || mapping_count != 0 {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    "invalid ITS Group node length or non-zero mapping count",
                ));
            }
            let its_count = usize::try_from(read_u32("IORT", bytes, offset + 16)?).map_err(|_| {
                DmaRemapError::new("IORT", Some(offset + 16), "ITS count exceeds address space")
            })?;
            let array_bytes = its_count.checked_mul(4).ok_or_else(|| {
                DmaRemapError::new("IORT", Some(offset + 16), "ITS array length overflow")
            })?;
            if ITS_GROUP_MIN_LEN
                .checked_add(array_bytes)
                .is_none_or(|len| len > node_len)
            {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset + 16),
                    "ITS identifier array extends past node end",
                ));
            }
            IortNodeKind::ItsGroup
        }
        NODE_NAMED_COMPONENT => {
            if node_len < NAMED_COMPONENT_MIN_LEN || fixed_min < NAMED_COMPONENT_MIN_LEN {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    "Named Component node is truncated or overlaps mappings",
                ));
            }
            let memory_properties = read_u64("IORT", bytes, offset + 20)?;
            let memory_address_limit = read_u8("IORT", bytes, offset + 28)?;
            let (raw_name, name_end) = read_nul_terminated_ascii(
                "IORT",
                bytes,
                offset + NAMED_COMPONENT_NAME_OFFSET,
                offset + mappings_start,
            )?;
            let normalized = normalize_acpi_path(&raw_name).map_err(|reason| {
                DmaRemapError::new(
                    "IORT",
                    Some(offset + NAMED_COMPONENT_NAME_OFFSET),
                    format!("invalid Named Component path '{raw_name}': {reason}"),
                )
            })?;
            if name_end > offset + mappings_start {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset + 12),
                    "Named Component device name overlaps ID mappings",
                ));
            }
            if table.named_components.contains_key(&normalized) {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    format!("duplicate Named Component path '{normalized}'"),
                ));
            }
            let idx = table.nodes.len();
            table.named_components.insert(normalized, idx);
            IortNodeKind::NamedComponent {
                memory_properties,
                memory_address_limit,
            }
        }
        NODE_PCI_ROOT_COMPLEX => {
            let min_len = if revision == 0 {
                ROOT_COMPLEX_REV0_MIN_LEN
            } else {
                ROOT_COMPLEX_REV1_MIN_LEN
            };
            if node_len < min_len || fixed_min < min_len {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    "PCI Root Complex node is truncated or overlaps mappings",
                ));
            }
            let memory_properties = read_u64("IORT", bytes, offset + 16)?;
            let segment = read_u32("IORT", bytes, offset + 28)?;
            let memory_address_limit = if revision >= 1 {
                read_u8("IORT", bytes, offset + 32)?
            } else {
                0
            };
            if table.pci_segments.contains_key(&segment) {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset + 28),
                    format!("duplicate PCI Root Complex node for segment {segment}"),
                ));
            }
            let idx = table.nodes.len();
            table.pci_segments.insert(segment, idx);
            IortNodeKind::PciRootComplex {
                memory_properties,
                memory_address_limit,
            }
        }
        NODE_SMMU => parse_smmu_v1v2_node(bytes, offset, node_len, fixed_min, mappings_start)?,
        NODE_SMMU_V3 => parse_smmu_v3_node(bytes, offset, revision, node_len, fixed_min, mapping_count)?,
        NODE_PMCG => {
            let min_len = if revision == 0 {
                PMCG_REV0_MIN_LEN
            } else {
                PMCG_REV1_MIN_LEN
            };
            if node_len < min_len || fixed_min < min_len {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    "PMCG node is truncated or overlaps mappings",
                ));
            }
            let node_reference = read_u32("IORT", bytes, offset + 28)?;
            IortNodeKind::Pmcg { node_reference }
        }
        NODE_RMR => {
            if node_len < RMR_MIN_LEN || fixed_min < RMR_MIN_LEN {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    "RMR node is truncated or overlaps mappings",
                ));
            }
            let rmr_count = read_u32("IORT", bytes, offset + 20)?;
            let rmr_offset = read_u32("IORT", bytes, offset + 24)?;
            validate_subarray(offset, RMR_MIN_LEN, mappings_start, rmr_offset, rmr_count, RMR_DESC_LEN, "RMR descriptor array")?;
            IortNodeKind::Rmr
        }
        NODE_IWB => {
            if node_len < IWB_MIN_LEN || fixed_min < IWB_MIN_LEN {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(offset),
                    "IWB node is truncated or overlaps mappings",
                ));
            }
            let _ = read_nul_terminated_ascii("IORT", bytes, offset + 26, offset + mappings_start)?;
            IortNodeKind::Iwb
        }
        _ => {
            return Err(DmaRemapError::new(
                "IORT",
                Some(offset),
                format!("unknown IORT node type {node_type}"),
            ));
        }
    };

    let mappings = parse_id_mappings(
        bytes,
        offset,
        end,
        node_type,
        mapping_count,
        mapping_offset,
    )?;
    Ok(IortNode {
        offset: node_offset_u32,
        kind,
        mappings,
    })
}

fn parse_smmu_v1v2_node(
    bytes: &[u8],
    offset: usize,
    node_len: usize,
    fixed_min: usize,
    mappings_start: usize,
) -> Result<IortNodeKind, DmaRemapError> {
    if node_len < SMMU_MIN_LEN || fixed_min < SMMU_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset),
            "SMMUv1/v2 node is truncated or overlaps mappings",
        ));
    }
    let base_address = read_u64("IORT", bytes, offset + 16)?;
    let span = read_u64("IORT", bytes, offset + 24)?;
    let model = read_u32("IORT", bytes, offset + 32)?;
    let flags = read_u32("IORT", bytes, offset + 36)?;
    if base_address == 0 || span == 0 {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset + 16),
            "SMMUv1/v2 base address and span must be non-zero",
        ));
    }
    if model > SMMU_MAX_MODEL {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset + 32),
            format!("unknown SMMUv1/v2 model {model}"),
        ));
    }
    let global_irq_offset = read_u32("IORT", bytes, offset + 40)?;
    if global_irq_offset != 0 {
        validate_subarray(
            offset,
            SMMU_MIN_LEN,
            mappings_start,
            global_irq_offset,
            1,
            SMMU_GSI_LEN,
            "SMMU global interrupt structure",
        )?;
    }
    let ctx_count = read_u32("IORT", bytes, offset + 44)?;
    let ctx_offset = read_u32("IORT", bytes, offset + 48)?;
    validate_subarray(
        offset,
        SMMU_MIN_LEN,
        mappings_start,
        ctx_offset,
        ctx_count,
        SMMU_INTERRUPT_LEN,
        "SMMU context interrupt array",
    )?;
    let pmu_count = read_u32("IORT", bytes, offset + 52)?;
    let pmu_offset = read_u32("IORT", bytes, offset + 56)?;
    validate_subarray(
        offset,
        SMMU_MIN_LEN,
        mappings_start,
        pmu_offset,
        pmu_count,
        SMMU_INTERRUPT_LEN,
        "SMMU PMU interrupt array",
    )?;
    Ok(IortNodeKind::SmmuV1V2 {
        base_address,
        model,
        flags,
    })
}

fn parse_smmu_v3_node(
    bytes: &[u8],
    offset: usize,
    revision: u8,
    node_len: usize,
    fixed_min: usize,
    mapping_count: u32,
) -> Result<IortNodeKind, DmaRemapError> {
    if node_len < SMMU_V3_MIN_LEN || fixed_min < SMMU_V3_MIN_LEN {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset),
            "SMMUv3 node is truncated or overlaps mappings",
        ));
    }
    let base_address = read_u64("IORT", bytes, offset + 16)?;
    let flags = read_u32("IORT", bytes, offset + 24)?;
    let model = read_u32("IORT", bytes, offset + 40)?;
    if base_address == 0 {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset + 16),
            "SMMUv3 base address must be non-zero",
        ));
    }
    if model > SMMU_V3_MAX_MODEL {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset + 40),
            format!("unknown SMMUv3 model {model}"),
        ));
    }
    if revision >= 1 && flags & SMMU_V3_FLAG_DEVICEID_VALID != 0 {
        let id_mapping_index = read_u32("IORT", bytes, offset + 64)?;
        if id_mapping_index >= mapping_count {
            return Err(DmaRemapError::new(
                "IORT",
                Some(offset + 64),
                format!(
                    "SMMUv3 id_mapping_index {id_mapping_index} >= mapping_count {mapping_count}"
                ),
            ));
        }
    }
    Ok(IortNodeKind::SmmuV3 {
        base_address,
        model,
        flags,
    })
}

fn checked_mappings_start(
    offset: usize,
    node_len: usize,
    mapping_count: u32,
    mapping_offset: u32,
) -> Result<(usize, usize), DmaRemapError> {
    if mapping_count == 0 {
        return Ok((node_len, node_len));
    }
    let start = usize::try_from(mapping_offset)
        .map_err(|_| DmaRemapError::new("IORT", Some(offset + 12), "mapping offset overflow"))?;
    let count = usize::try_from(mapping_count)
        .map_err(|_| DmaRemapError::new("IORT", Some(offset + 8), "mapping count overflow"))?;
    let bytes_len = count.checked_mul(IORT_ID_MAPPING_LEN).ok_or_else(|| {
        DmaRemapError::new("IORT", Some(offset + 8), "ID mapping array length overflow")
    })?;
    if start < IORT_NODE_HEADER_LEN || start % 4 != 0 || start.checked_add(bytes_len).is_none_or(|end| end > node_len)
    {
        return Err(DmaRemapError::new(
            "IORT",
            Some(offset + 12),
            format!("ID mapping array ({start:#x}, count={count}) is invalid for node length {node_len}"),
        ));
    }
    Ok((start, start))
}

fn validate_subarray(
    node_offset: usize,
    min_offset: usize,
    limit: usize,
    sub_offset: u32,
    count: u32,
    elem_len: usize,
    label: &str,
) -> Result<(), DmaRemapError> {
    if count == 0 {
        return Ok(());
    }
    let start = usize::try_from(sub_offset)
        .map_err(|_| DmaRemapError::new("IORT", Some(node_offset), format!("{label} offset overflow")))?;
    let len = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(elem_len))
        .ok_or_else(|| {
            DmaRemapError::new("IORT", Some(node_offset), format!("{label} length overflow"))
        })?;
    if start < min_offset || start.checked_add(len).is_none_or(|end| end > limit) {
        return Err(DmaRemapError::new(
            "IORT",
            Some(node_offset),
            format!("{label} ({start:#x}, len={len}) is out of node bounds"),
        ));
    }
    Ok(())
}

fn parse_id_mappings(
    bytes: &[u8],
    node_offset: usize,
    node_end: usize,
    node_type: u8,
    mapping_count: u32,
    mapping_offset: u32,
) -> Result<Vec<IortIdMapping>, DmaRemapError> {
    let mut mappings = Vec::with_capacity(mapping_count as usize);
    for idx in 0..mapping_count {
        let entry_offset = node_offset + mapping_offset as usize + (idx as usize) * IORT_ID_MAPPING_LEN;
        if entry_offset + IORT_ID_MAPPING_LEN > node_end {
            return Err(DmaRemapError::new(
                "IORT",
                Some(entry_offset),
                "ID mapping extends past node end",
            ));
        }
        let input_base = read_u32("IORT", bytes, entry_offset)?;
        let id_count = read_u32("IORT", bytes, entry_offset + 4)?;
        let output_base = read_u32("IORT", bytes, entry_offset + 8)?;
        let output_reference = read_u32("IORT", bytes, entry_offset + 12)?;
        let flags = read_u32("IORT", bytes, entry_offset + 16)?;
        let single_mapping = flags & ID_MAPPING_FLAG_SINGLE != 0;
        if single_mapping {
            if !matches!(
                node_type,
                NODE_NAMED_COMPONENT | NODE_PCI_ROOT_COMPLEX | NODE_IWB
            ) {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(entry_offset + 16),
                    format!("SINGLE_MAPPING flag is invalid on IORT node type {node_type}"),
                ));
            }
        } else {
            if input_base.checked_add(id_count).is_none() {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(entry_offset),
                    "ID mapping input range overflows u32",
                ));
            }
            if output_base.checked_add(id_count).is_none() {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(entry_offset + 8),
                    "ID mapping output range overflows u32",
                ));
            }
        }
        mappings.push(IortIdMapping {
            offset: entry_offset,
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
                    Some(mapping.offset + 12),
                    "ID mapping references its own node",
                ));
            }
            let _ = table.resolve_node(mapping.output_reference, mapping.offset + 12)?;
        }
        if let IortNodeKind::Pmcg { node_reference } = node.kind {
            if node_reference == node.offset {
                return Err(DmaRemapError::new(
                    "IORT",
                    Some(node.offset as usize + 28),
                    "PMCG node reference points to itself",
                ));
            }
            let _ = table.resolve_node(node_reference, node.offset as usize + 28)?;
        }
    }
    Ok(())
}

fn map_id(mapping: IortIdMapping, input_id: u32) -> Option<u32> {
    if mapping.single_mapping {
        return Some(mapping.output_base);
    }
    let end = mapping.input_base.checked_add(mapping.id_count)?;
    if (mapping.input_base..=end).contains(&input_id) {
        let delta = input_id - mapping.input_base;
        return mapping.output_base.checked_add(delta);
    }
    None
}

fn smmu_match_for_target(
    target: &IortNode,
    mapping: IortIdMapping,
    output_id: u32,
    memory_properties: u64,
    memory_address_limit: u8,
) -> Result<Option<IortMatch>, DmaRemapError> {
    match target.kind {
        IortNodeKind::ItsGroup => Ok(None),
        IortNodeKind::SmmuV1V2 {
            base_address,
            model,
            flags,
        } => Ok(Some(IortMatch {
            smmu_kind: IortSmmuKind::SmmuV1V2,
            node_offset: target.offset,
            model,
            base_address,
            smmu_flags: flags,
            output_id,
            id_count: mapping.id_count,
            single_mapping: mapping.single_mapping,
            memory_properties,
            memory_address_limit,
        })),
        IortNodeKind::SmmuV3 {
            base_address,
            model,
            flags,
        } => Ok(Some(IortMatch {
            smmu_kind: IortSmmuKind::SmmuV3,
            node_offset: target.offset,
            model,
            base_address,
            smmu_flags: flags,
            output_id,
            id_count: mapping.id_count,
            single_mapping: mapping.single_mapping,
            memory_properties,
            memory_address_limit,
        })),
        _ => Err(DmaRemapError::new(
            "IORT",
            Some(mapping.offset + 12),
            format!(
                "unsupported ID mapping target node at offset {:#x}",
                target.offset
            ),
        )),
    }
}
