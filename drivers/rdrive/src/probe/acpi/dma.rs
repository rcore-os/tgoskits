use alloc::{format, vec::Vec};
use core::str::FromStr;

use acpi::aml::{
    AmlError, Interpreter,
    namespace::{AmlName, NamespaceLevelKind},
    object::Object,
};

use super::{
    AcpiHandler, AcpiPciNamespace, AcpiPciRoot, System, eval_integer_child, eval_wrapped_child,
    on_probe_error,
};
use crate::{
    error::DriverError,
    probe::{OnProbeError, pci::PciAddress},
};

const ADDR_SPACE_WORD_TAG: u8 = 0x08;
const ADDR_SPACE_DWORD_TAG: u8 = 0x07;
const ADDR_SPACE_QWORD_TAG: u8 = 0x0a;
const ADDR_SPACE_EXTENDED_TAG: u8 = 0x0b;

const SMALL_END_TAG: u8 = 0x0f;

const RESOURCE_TYPE_MEMORY: u8 = 0;
const RESOURCE_TYPE_IO: u8 = 1;
const RESOURCE_TYPE_BUS_NUMBER: u8 = 2;

const GENERAL_FLAG_CONSUMER: u8 = 1 << 0;
const GENERAL_FLAG_MIN_FIXED: u8 = 1 << 2;
const GENERAL_FLAG_MAX_FIXED: u8 = 1 << 3;
const GENERAL_FLAGS_RESERVED_MASK: u8 = 0xf0;

const MEMORY_FLAG_TYPE_TRANSLATION: u8 = 1 << 5;
const MEMORY_FLAGS_RESERVED_MASK: u8 = 0xc0;

const EXT_ADDR_SPACE_PAYLOAD_LEN: usize = 53;
const EXT_ADDR_SPACE_REVISION: u8 = 1;
const PCI_ADR_WILDCARD_FUNCTION: u16 = 0xffff;

/// One memory address range declared by an ACPI `_DMA` object.
///
/// The range maps device-visible DMA addresses `[dma_start, dma_start + length)`
/// to CPU physical addresses `[cpu_start, cpu_start + length)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiDmaRange {
    /// Starting CPU physical address (`_MIN + _TRA`).
    pub cpu_start: u64,
    /// Starting DMA/bus address (`_MIN`).
    pub dma_start: u64,
    /// Length of the DMA window in bytes (`_LEN`).
    pub length: u64,
}

/// Firmware DMA configuration facts collected from ACPI for one requester.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpiDmaConfig {
    /// Explicit `_DMA` memory windows when declared by the requester or an
    /// ancestor. `None` means no `_DMA` object was declared or AML was disabled.
    pub ranges: Option<Vec<AcpiDmaRange>>,
    /// Inherited `_CCA` cache-coherency declaration (`None` when absent).
    pub coherent: Option<bool>,
    /// Whether the AML namespace was loaded and consulted.
    pub aml_loaded: bool,
}

impl AcpiDmaConfig {
    fn without_aml() -> Self {
        Self {
            ranges: None,
            coherent: None,
            aml_loaded: false,
        }
    }
}

pub(super) fn read_device_dma_config(
    system: &System,
    path: &str,
) -> Result<AcpiDmaConfig, OnProbeError> {
    let Some(interpreter) = &system.interpreter else {
        return Ok(AcpiDmaConfig::without_aml());
    };
    let aml_path = AmlName::from_str(path).map_err(on_probe_error)?;
    eval_device_dma_config(interpreter, &aml_path)
}

pub(super) fn read_pci_dma_config(
    system: &System,
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<AcpiDmaConfig, OnProbeError> {
    let Some(interpreter) = &system.interpreter else {
        return Ok(AcpiDmaConfig::without_aml());
    };
    if let Some(err) = &system.pci_error {
        return Err(OnProbeError::other(format!(
            "ACPI PCI namespace discovery failed: {err}"
        )));
    }
    let Some(pci) = &system.pci else {
        return Err(OnProbeError::other(
            "ACPI PCI namespace is unavailable while AML is loaded",
        ));
    };
    validate_pci_bridge_path(address, bridges)?;
    let root = match_pci_root(pci, address, bridges)?;
    let root_path = AmlName::from_str(&root.path).map_err(on_probe_error)?;
    let requester_path = resolve_pci_requester_node(interpreter, &root_path, address, bridges)?;
    eval_device_dma_config(interpreter, &requester_path)
}

pub(super) fn read_pci_root_bus_ranges(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
) -> Result<Vec<(u8, u8)>, DriverError> {
    let Some(crs) = eval_wrapped_child(interpreter, path, "_CRS")
        .map_err(|err| DriverError::Unknown(format!("{}: {err:?}", path.as_string())))?
    else {
        return Ok(Vec::new());
    };
    let Object::Buffer(ref bytes) = *crs else {
        return Err(DriverError::Unknown(format!(
            "ACPI PCI root {} _CRS must evaluate to a Buffer",
            path.as_string()
        )));
    };
    parse_bus_number_ranges(bytes).map_err(|msg| {
        DriverError::Unknown(format!("ACPI PCI root {} _CRS {msg}", path.as_string()))
    })
}

fn validate_pci_bridge_path(
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<(), OnProbeError> {
    let segment = address.segment();
    for (index, &bridge) in bridges.iter().enumerate() {
        if bridge.segment() != segment {
            return Err(OnProbeError::other(format!(
                "ACPI PCI bridge {bridge} segment does not match endpoint {address}"
            )));
        }
        let next = bridges.get(index + 1).copied().unwrap_or(address);
        if bridge.bus() == next.bus() {
            return Err(OnProbeError::other(format!(
                "ACPI PCI bridge path contains same-bus hop from {bridge} to {next}"
            )));
        }
    }
    Ok(())
}

fn match_pci_root<'a>(
    pci: &'a AcpiPciNamespace,
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<&'a AcpiPciRoot, OnProbeError> {
    let segment = address.segment();
    let root_bus = bridges.first().map_or(address.bus(), PciAddress::bus);
    let exact: Vec<&AcpiPciRoot> = pci
        .roots
        .iter()
        .filter(|root| root.segment == segment && root.bus == root_bus)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        return Err(OnProbeError::other(format!(
            "multiple ACPI PCI roots match segment {segment} bus {root_bus:#x}"
        )));
    }
    let by_range: Vec<&AcpiPciRoot> = pci
        .roots
        .iter()
        .filter(|root| {
            root.segment == segment
                && root
                    .bus_ranges
                    .iter()
                    .any(|&(start, end)| (start..=end).contains(&root_bus))
        })
        .collect();
    if by_range.len() == 1 {
        return Ok(by_range[0]);
    }
    if by_range.len() > 1 {
        return Err(OnProbeError::other(format!(
            "multiple ACPI PCI roots cover segment {segment} bus {root_bus:#x}"
        )));
    }
    Err(OnProbeError::other(format!(
        "no ACPI PCI root matches segment {segment} bus {root_bus:#x} for endpoint {address}"
    )))
}

fn resolve_pci_requester_node(
    interpreter: &Interpreter<AcpiHandler>,
    root_path: &AmlName,
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<AmlName, OnProbeError> {
    let mut current = root_path.clone();
    for hop in bridges.iter().copied().chain(core::iter::once(address)) {
        match find_pci_child(interpreter, &current, hop)? {
            Some(child) => current = child,
            None => break,
        }
    }
    Ok(current)
}

fn find_pci_child(
    interpreter: &Interpreter<AcpiHandler>,
    parent: &AmlName,
    address: PciAddress,
) -> Result<Option<AmlName>, OnProbeError> {
    let children = collect_direct_device_children(interpreter, parent)?;
    let exact_adr = (u64::from(address.device()) << 16) | u64::from(address.function());
    let wildcard_adr = (u64::from(address.device()) << 16) | u64::from(PCI_ADR_WILDCARD_FUNCTION);
    let mut exact_match: Option<AmlName> = None;
    let mut wildcard_match: Option<AmlName> = None;

    for child in children {
        let Some(adr) = eval_integer_child(interpreter, &child, "_ADR").map_err(on_probe_error)?
        else {
            continue;
        };
        if adr == exact_adr {
            if exact_match.is_some() {
                return Err(OnProbeError::other(format!(
                    "multiple ACPI PCI children under {} share _ADR {exact_adr:#x}",
                    parent.as_string()
                )));
            }
            exact_match = Some(child);
        } else if adr == wildcard_adr {
            if wildcard_match.is_some() {
                return Err(OnProbeError::other(format!(
                    "multiple ACPI PCI children under {} share wildcard _ADR {wildcard_adr:#x}",
                    parent.as_string()
                )));
            }
            wildcard_match = Some(child);
        }
    }

    Ok(exact_match.or(wildcard_match))
}

fn collect_direct_device_children(
    interpreter: &Interpreter<AcpiHandler>,
    parent: &AmlName,
) -> Result<Vec<AmlName>, OnProbeError> {
    let mut children = Vec::new();
    let mut namespace = interpreter.namespace.lock().clone();
    namespace
        .traverse(|path, level| {
            if level.kind == NamespaceLevelKind::Device
                && path.parent().ok().as_ref() == Some(parent)
            {
                children.push(path.clone());
            }
            Ok(true)
        })
        .map_err(on_probe_error)?;
    Ok(children)
}

fn eval_device_dma_config(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
) -> Result<AcpiDmaConfig, OnProbeError> {
    let ancestors = collect_device_ancestors(interpreter, path)?;
    let ranges = read_inherited_dma_ranges(interpreter, &ancestors)?;
    let coherent = read_inherited_cca(interpreter, &ancestors)?;
    Ok(AcpiDmaConfig {
        ranges,
        coherent,
        aml_loaded: true,
    })
}

fn collect_device_ancestors(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
) -> Result<Vec<AmlName>, OnProbeError> {
    let mut lineage = Vec::new();
    let mut current = path.clone();
    loop {
        lineage.push(current.clone());
        match current.parent() {
            Ok(parent) => current = parent,
            Err(AmlError::RootHasNoParent) => break,
            Err(err) => return Err(on_probe_error(err)),
        }
    }

    let mut device_nodes = Vec::new();
    {
        let mut namespace = interpreter.namespace.lock().clone();
        namespace
            .traverse(|candidate, level| {
                if level.kind == NamespaceLevelKind::Device
                    && lineage.iter().any(|entry| entry == candidate)
                {
                    device_nodes.push(candidate.clone());
                }
                Ok(true)
            })
            .map_err(on_probe_error)?;
    }

    // Preserve bottom-up order (requester first, outermost device ancestor last).
    let ancestors: Vec<AmlName> = lineage
        .into_iter()
        .filter(|entry| device_nodes.iter().any(|node| node == entry))
        .collect();
    if ancestors.first() != Some(path) {
        return Err(OnProbeError::other(format!(
            "ACPI device {} was not found in namespace",
            path.as_string()
        )));
    }
    Ok(ancestors)
}

fn read_inherited_dma_ranges(
    interpreter: &Interpreter<AcpiHandler>,
    ancestors_bottom_up: &[AmlName],
) -> Result<Option<Vec<AcpiDmaRange>>, OnProbeError> {
    for ancestor in ancestors_bottom_up {
        let Some(dma_obj) =
            eval_wrapped_child(interpreter, ancestor, "_DMA").map_err(on_probe_error)?
        else {
            continue;
        };
        let Object::Buffer(ref dma_bytes) = *dma_obj else {
            return Err(OnProbeError::other(format!(
                "ACPI object {} _DMA must evaluate to a Buffer",
                ancestor.as_string()
            )));
        };
        // Per Linux `acpi_dma_get_range` and the ACPI spec, `_DMA` is valid
        // only when `_CRS` is also present on the same ACPI object.
        verify_crs_present_and_valid(interpreter, ancestor)?;
        let ranges = parse_dma_ranges(dma_bytes, ancestor)?;
        if ranges.is_empty() {
            return Err(OnProbeError::other(format!(
                "ACPI object {} _DMA declared no valid memory ranges",
                ancestor.as_string()
            )));
        }
        return Ok(Some(ranges));
    }
    Ok(None)
}

fn verify_crs_present_and_valid(
    interpreter: &Interpreter<AcpiHandler>,
    object: &AmlName,
) -> Result<(), OnProbeError> {
    let Some(crs_obj) = eval_wrapped_child(interpreter, object, "_CRS").map_err(on_probe_error)?
    else {
        return Err(OnProbeError::other(format!(
            "ACPI object {} declares _DMA without required _CRS",
            object.as_string()
        )));
    };
    let Object::Buffer(ref crs_bytes) = *crs_obj else {
        return Err(OnProbeError::other(format!(
            "ACPI object {} _CRS must evaluate to a Buffer",
            object.as_string()
        )));
    };
    scan_resource_template(crs_bytes, |_, _| Ok(())).map_err(|msg| {
        OnProbeError::other(format!("ACPI object {} _CRS {msg}", object.as_string()))
    })
}

fn read_inherited_cca(
    interpreter: &Interpreter<AcpiHandler>,
    ancestors_bottom_up: &[AmlName],
) -> Result<Option<bool>, OnProbeError> {
    // Coherency inherits top-down from the outermost declaring device ancestor,
    // matching Linux `acpi_init_coherency`.
    for ancestor in ancestors_bottom_up.iter().rev() {
        let Some(value) =
            eval_integer_child(interpreter, ancestor, "_CCA").map_err(on_probe_error)?
        else {
            continue;
        };
        return match value {
            0 => Ok(Some(false)),
            1 => Ok(Some(true)),
            _ => Err(OnProbeError::other(format!(
                "ACPI object {} _CCA has invalid value {value}",
                ancestor.as_string()
            ))),
        };
    }
    Ok(None)
}

fn parse_bus_number_ranges(bytes: &[u8]) -> Result<Vec<(u8, u8)>, &'static str> {
    let mut ranges = Vec::new();
    scan_resource_template(bytes, |item_type, desc| {
        let Some((width, extended)) = address_space_layout(item_type) else {
            return Ok(());
        };
        let fields = decode_address_space_fields(desc, width, extended)?;
        if fields.resource_type != RESOURCE_TYPE_BUS_NUMBER {
            return Ok(());
        }
        let start = u8::try_from(fields.min).map_err(|_| "bus number range start exceeds u8")?;
        let end = u8::try_from(fields.max).map_err(|_| "bus number range end exceeds u8")?;
        if end < start {
            return Err("bus number range end is below start");
        }
        let expected_len = fields
            .max
            .checked_sub(fields.min)
            .and_then(|delta| delta.checked_add(1))
            .ok_or("bus number range length overflow")?;
        if fields.length != expected_len {
            return Err("bus number range length does not match min and max");
        }
        ranges.push((start, end));
        Ok(())
    })?;
    Ok(ranges)
}

fn parse_dma_ranges(bytes: &[u8], object: &AmlName) -> Result<Vec<AcpiDmaRange>, OnProbeError> {
    let mut ranges = Vec::new();
    scan_resource_template(bytes, |item_type, desc| {
        let Some((width, extended)) = address_space_layout(item_type) else {
            return Ok(());
        };
        if let Some(range) = decode_dma_address_space(desc, width, extended)? {
            ranges.push(range);
        }
        Ok(())
    })
    .map_err(|msg| OnProbeError::other(format!("ACPI object {} _DMA {msg}", object.as_string())))?;
    Ok(ranges)
}

fn scan_resource_template(
    bytes: &[u8],
    mut on_large: impl FnMut(u8, &[u8]) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    if bytes.is_empty() {
        return Err("resource buffer is empty");
    }
    let mut offset = 0usize;
    let mut saw_end_tag = false;
    while offset < bytes.len() {
        let tag = bytes[offset];
        if tag & 0x80 != 0 {
            if bytes.len() - offset < 3 {
                return Err("truncated large resource descriptor header");
            }
            let item_type = tag & 0x7f;
            if matches!(item_type, 0x00 | 0x13..=0x7f) {
                return Err("reserved large resource descriptor type");
            }
            let payload_len =
                usize::from(u16::from_le_bytes([bytes[offset + 1], bytes[offset + 2]]));
            let total_len = 3usize
                .checked_add(payload_len)
                .ok_or("large resource descriptor length overflow")?;
            if bytes.len() - offset < total_len {
                return Err("truncated large resource descriptor payload");
            }
            let desc = &bytes[offset..offset + total_len];
            on_large(item_type, desc)?;
            offset += total_len;
        } else {
            let item_type = (tag >> 3) & 0x0f;
            let payload_len = usize::from(tag & 0x07);
            let total_len = 1 + payload_len;
            if bytes.len() - offset < total_len {
                return Err("truncated small resource descriptor");
            }
            if matches!(item_type, 0x00..=0x03 | 0x0b..=0x0d) {
                return Err("reserved small resource descriptor type");
            }
            if item_type == SMALL_END_TAG {
                if payload_len != 1 {
                    return Err("invalid end tag length");
                }
                let end = offset + total_len;
                let checksum = bytes[offset + 1];
                if checksum != 0 {
                    let sum = bytes[..end]
                        .iter()
                        .fold(0u8, |acc, byte| acc.wrapping_add(*byte));
                    if sum != 0 {
                        return Err("invalid resource template checksum");
                    }
                }
                if end != bytes.len() {
                    return Err("trailing bytes after resource end tag");
                }
                saw_end_tag = true;
                break;
            }
            offset += total_len;
        }
    }
    if !saw_end_tag {
        return Err("missing resource end tag");
    }
    Ok(())
}

fn address_space_layout(item_type: u8) -> Option<(usize, bool)> {
    match item_type {
        ADDR_SPACE_WORD_TAG => Some((2, false)),
        ADDR_SPACE_DWORD_TAG => Some((4, false)),
        ADDR_SPACE_QWORD_TAG => Some((8, false)),
        ADDR_SPACE_EXTENDED_TAG => Some((8, true)),
        _ => None,
    }
}

fn decode_dma_address_space(
    desc: &[u8],
    width: usize,
    extended: bool,
) -> Result<Option<AcpiDmaRange>, &'static str> {
    let fields = decode_address_space_fields(desc, width, extended)?;
    match fields.resource_type {
        RESOURCE_TYPE_MEMORY => {}
        RESOURCE_TYPE_IO | RESOURCE_TYPE_BUS_NUMBER => return Ok(None),
        3..=191 => return Err("reserved address space resource type"),
        192..=255 => return Err("unsupported vendor-defined address space resource type"),
    }
    if fields.general_flags & GENERAL_FLAGS_RESERVED_MASK != 0 {
        return Err("reserved general flags set in address space descriptor");
    }
    if fields.general_flags & GENERAL_FLAG_CONSUMER != 0 {
        return Err("consumer address space descriptor is invalid in _DMA");
    }
    if fields.general_flags & (GENERAL_FLAG_MIN_FIXED | GENERAL_FLAG_MAX_FIXED)
        != (GENERAL_FLAG_MIN_FIXED | GENERAL_FLAG_MAX_FIXED)
    {
        return Err("non-fixed address space descriptor is invalid in _DMA");
    }
    if fields.type_specific_flags & MEMORY_FLAGS_RESERVED_MASK != 0 {
        return Err("reserved memory flags set in address space descriptor");
    }
    if fields.type_specific_flags & MEMORY_FLAG_TYPE_TRANSLATION != 0 {
        return Err("type-translated memory descriptor is invalid in _DMA");
    }
    if fields.granularity != 0 && (fields.granularity & fields.granularity.wrapping_add(1)) != 0 {
        return Err("invalid address space granularity mask");
    }
    if fields.length == 0 {
        return Err("zero-length _DMA address space descriptor");
    }
    if fields.max < fields.min {
        return Err("address space max is below min");
    }
    let expected_len = fields
        .max
        .checked_sub(fields.min)
        .and_then(|delta| delta.checked_add(1))
        .ok_or("address space range length overflow")?;
    if fields.length != expected_len {
        return Err("address space length does not match min and max");
    }
    let cpu_start = fields
        .min
        .checked_add(fields.translation_offset)
        .ok_or("address space translation offset overflow")?;
    cpu_start
        .checked_add(fields.length - 1)
        .ok_or("translated CPU address range overflow")?;
    Ok(Some(AcpiDmaRange {
        cpu_start,
        dma_start: fields.min,
        length: fields.length,
    }))
}

struct AddressSpaceFields {
    resource_type: u8,
    general_flags: u8,
    type_specific_flags: u8,
    granularity: u64,
    min: u64,
    max: u64,
    translation_offset: u64,
    length: u64,
}

fn decode_address_space_fields(
    desc: &[u8],
    width: usize,
    extended: bool,
) -> Result<AddressSpaceFields, &'static str> {
    if extended {
        if desc.len() != 3 + EXT_ADDR_SPACE_PAYLOAD_LEN {
            return Err("invalid extended address space descriptor length");
        }
        if desc[6] != EXT_ADDR_SPACE_REVISION {
            return Err("unsupported extended address space descriptor revision");
        }
        if desc[7] != 0 {
            return Err("reserved byte set in extended address space descriptor");
        }
        return Ok(AddressSpaceFields {
            resource_type: desc[3],
            general_flags: desc[4],
            type_specific_flags: desc[5],
            granularity: read_le_uint(&desc[8..16]),
            min: read_le_uint(&desc[16..24]),
            max: read_le_uint(&desc[24..32]),
            translation_offset: read_le_uint(&desc[32..40]),
            length: read_le_uint(&desc[40..48]),
        });
    }

    let fixed_len = 6 + 5 * width;
    if desc.len() < fixed_len {
        return Err("truncated address space descriptor");
    }
    if desc.len() > fixed_len {
        let extra = &desc[fixed_len..];
        if extra.len() < 2 || extra[extra.len() - 1] != 0 {
            return Err("invalid optional resource source in address space descriptor");
        }
    }
    let fields = &desc[6..fixed_len];
    Ok(AddressSpaceFields {
        resource_type: desc[3],
        general_flags: desc[4],
        type_specific_flags: desc[5],
        granularity: read_le_uint(&fields[0..width]),
        min: read_le_uint(&fields[width..2 * width]),
        max: read_le_uint(&fields[2 * width..3 * width]),
        translation_offset: read_le_uint(&fields[3 * width..4 * width]),
        length: read_le_uint(&fields[4 * width..5 * width]),
    })
}

fn read_le_uint(bytes: &[u8]) -> u64 {
    let mut value = [0u8; 8];
    value[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(value)
}
