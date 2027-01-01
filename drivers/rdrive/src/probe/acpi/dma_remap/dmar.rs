//! Strict Intel DMA Remapping (DMAR) table parser and matcher.
//!
//! Layout and matching rules follow the Intel VT-d specification (DRHD, RMRR,
//! ATSR, RHSA, ANDD, SATC, SIDP, and Device Scope entries) and Linux v6.12
//! `drivers/iommu/intel/dmar.c` scope semantics, without ignoring malformed
//! entries.

use alloc::{collections::BTreeMap, format, string::String, vec::Vec};

use super::{
    DmaRemapError, normalize_acpi_path, read_nul_terminated_ascii, read_u8, read_u16, read_u64,
};
use crate::probe::pci::PciAddress;

const DMAR_HEADER_LEN: usize = 48;
const DMAR_SUBTABLE_HEADER_LEN: usize = 4;
const DRHD_MIN_LEN: usize = 16;
const RMRR_MIN_LEN: usize = 24;
const ATSR_MIN_LEN: usize = 8;
const RHSA_LEN: usize = 20;
const ANDD_MIN_LEN: usize = 9;
const SATC_MIN_LEN: usize = 8;
const SIDP_MIN_LEN: usize = 8;
const DEVICE_SCOPE_HEADER_LEN: usize = 6;

const DMAR_TYPE_DRHD: u16 = 0;
const DMAR_TYPE_RMRR: u16 = 1;
const DMAR_TYPE_ATSR: u16 = 2;
const DMAR_TYPE_RHSA: u16 = 3;
const DMAR_TYPE_ANDD: u16 = 4;
const DMAR_TYPE_SATC: u16 = 5;
const DMAR_TYPE_SIDP: u16 = 6;

const DRHD_FLAG_INCLUDE_PCI_ALL: u8 = 1;

const SCOPE_ENDPOINT: u8 = 1;
const SCOPE_BRIDGE: u8 = 2;
const SCOPE_IOAPIC: u8 = 3;
const SCOPE_HPET: u8 = 4;
const SCOPE_NAMESPACE: u8 = 5;

const PAGE_OFFSET_MASK: u64 = 0xfff;

/// Parsed and validated Intel DMAR table.
#[derive(Debug, Default)]
pub(super) struct DmarTable {
    host_address_width: u8,
    drhds: Vec<DrhdUnit>,
    rmrrs: Vec<RmrrUnit>,
    andds: BTreeMap<u8, String>,
    andd_paths: Vec<String>,
}

#[derive(Debug)]
struct DrhdUnit {
    offset: usize,
    segment: u16,
    register_base_address: u64,
    include_all: bool,
    scopes: Vec<DeviceScope>,
}

#[derive(Debug)]
struct RmrrUnit {
    offset: usize,
    segment: u16,
    scopes: Vec<DeviceScope>,
}

#[derive(Debug)]
struct DeviceScope {
    scope_type: u8,
    enumeration_id: u8,
    start_bus: u8,
    path: Vec<(u8, u8)>,
}

/// Matched Intel DMAR DRHD facts returned for backend handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmarMatch {
    /// Host address width advertised by DMAR (bits minus one).
    pub(crate) host_address_width: u8,
    /// PCI segment group covered by the matched DRHD.
    pub(crate) segment: u16,
    /// Page-aligned physical MMIO base address of the VT-d unit.
    pub(crate) register_base_address: u64,
    /// True when matched via `INCLUDE_PCI_ALL` rather than an explicit scope.
    pub(crate) include_all: bool,
    /// How the requester matched this DRHD unit.
    pub(crate) scope: DmarMatchScope,
    /// Number of RMRR regions in the same segment that match this requester.
    pub(crate) rmrr_count: usize,
}

/// Kind of DMAR scope that matched a requester.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DmarMatchScope {
    IncludePciAll,
    PciEndpoint,
    PciBridgeSubHierarchy,
    AcpiNamespaceDevice { device_number: u8 },
}

impl DmarTable {
    /// Matches a PCI requester chain `[bridges..., endpoint]` against DRHD units.
    pub(super) fn match_pci(
        &self,
        address: PciAddress,
        full_chain: &[PciAddress],
        known_root_buses: &[u8],
    ) -> Result<Option<DmarMatch>, DmaRemapError> {
        let mut explicit_match: Option<(usize, DmarMatchScope)> = None;
        for (idx, drhd) in self.drhds.iter().enumerate() {
            if drhd.segment != address.segment() {
                continue;
            }
            if let Some(scope_kind) = match_drhd_pci_scopes(drhd, full_chain) {
                if let Some((prev_idx, _)) = explicit_match
                    && prev_idx != idx
                {
                    return Err(DmaRemapError::new(
                        "DMAR",
                        Some(drhd.offset),
                        format!(
                            "PCI {address} matches multiple DRHD units ({:#x} and {:#x})",
                            self.drhds[prev_idx].register_base_address, drhd.register_base_address
                        ),
                    ));
                }
                explicit_match = Some((idx, scope_kind));
            }
        }

        if let Some((idx, scope)) = explicit_match {
            let drhd = &self.drhds[idx];
            return Ok(Some(DmarMatch {
                host_address_width: self.host_address_width,
                segment: drhd.segment,
                register_base_address: drhd.register_base_address,
                include_all: false,
                scope,
                rmrr_count: self.count_matching_pci_rmrr(address.segment(), full_chain),
            }));
        }

        let start_bus = full_chain[0].bus();
        if !known_root_buses.contains(&start_bus) {
            for drhd in &self.drhds {
                if drhd.segment != address.segment() {
                    continue;
                }
                for scope in &drhd.scopes {
                    if matches!(scope.scope_type, SCOPE_ENDPOINT | SCOPE_BRIDGE)
                        && scope.start_bus < start_bus
                    {
                        return Err(DmaRemapError::new(
                            "DMAR",
                            Some(drhd.offset),
                            format!(
                                "incomplete PCI bridge path for {address}: root bus {start_bus} \
                                 is unconfirmed and DRHD has scope starting at bus {}",
                                scope.start_bus
                            ),
                        ));
                    }
                }
            }
        }

        if let Some(drhd) = self
            .drhds
            .iter()
            .find(|drhd| drhd.segment == address.segment() && drhd.include_all)
        {
            return Ok(Some(DmarMatch {
                host_address_width: self.host_address_width,
                segment: drhd.segment,
                register_base_address: drhd.register_base_address,
                include_all: true,
                scope: DmarMatchScope::IncludePciAll,
                rmrr_count: self.count_matching_pci_rmrr(address.segment(), full_chain),
            }));
        }
        Ok(None)
    }

    /// Matches a normalized absolute ACPI namespace device path against DRHD
    /// `ACPI_NAMESPACE_DEVICE` scopes resolved through ANDD entries.
    pub(super) fn match_device(
        &self,
        normalized_path: &str,
    ) -> Result<Option<DmarMatch>, DmaRemapError> {
        let mut matched: Option<(usize, u8)> = None;
        for (idx, drhd) in self.drhds.iter().enumerate() {
            for scope in &drhd.scopes {
                if scope.scope_type != SCOPE_NAMESPACE {
                    continue;
                }
                let Some(andd_path) = self.andds.get(&scope.enumeration_id) else {
                    continue;
                };
                if andd_path != normalized_path {
                    continue;
                }
                if let Some((prev_idx, _)) = matched
                    && prev_idx != idx
                {
                    return Err(DmaRemapError::new(
                        "DMAR",
                        Some(drhd.offset),
                        format!(
                            "ACPI device {normalized_path} matches multiple DRHD units ({:#x} \
                             and {:#x})",
                            self.drhds[prev_idx].register_base_address, drhd.register_base_address
                        ),
                    ));
                }
                matched = Some((idx, scope.enumeration_id));
            }
        }
        let Some((idx, device_number)) = matched else {
            return Ok(None);
        };
        let drhd = &self.drhds[idx];
        let rmrr_count = self
            .rmrrs
            .iter()
            .filter(|rmrr| {
                rmrr.scopes.iter().any(|scope| {
                    scope.scope_type == SCOPE_NAMESPACE
                        && self
                            .andds
                            .get(&scope.enumeration_id)
                            .is_some_and(|path| path == normalized_path)
                })
            })
            .count();
        Ok(Some(DmarMatch {
            host_address_width: self.host_address_width,
            segment: drhd.segment,
            register_base_address: drhd.register_base_address,
            include_all: false,
            scope: DmarMatchScope::AcpiNamespaceDevice { device_number },
            rmrr_count,
        }))
    }

    fn count_matching_pci_rmrr(&self, segment: u16, full_chain: &[PciAddress]) -> usize {
        self.rmrrs
            .iter()
            .filter(|rmrr| {
                rmrr.segment == segment
                    && rmrr
                        .scopes
                        .iter()
                        .any(|scope| scope_matches_pci(scope, full_chain))
            })
            .count()
    }
}

/// Parses and validates an entire DMAR table byte slice.
pub(super) fn parse_dmar(bytes: &[u8]) -> Result<DmarTable, DmaRemapError> {
    if bytes.len() < DMAR_HEADER_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(0),
            format!(
                "table length {} is shorter than DMAR header ({DMAR_HEADER_LEN})",
                bytes.len()
            ),
        ));
    }

    let mut table = DmarTable {
        host_address_width: read_u8("DMAR", bytes, 36)?,
        ..DmarTable::default()
    };
    let mut include_all_segments: Vec<u16> = Vec::new();
    let mut offset = DMAR_HEADER_LEN;

    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        if remaining < DMAR_SUBTABLE_HEADER_LEN {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                format!("trailing {remaining} byte(s) cannot hold a DMAR subtable header"),
            ));
        }
        let sub_type = read_u16("DMAR", bytes, offset)?;
        let sub_len = usize::from(read_u16("DMAR", bytes, offset + 2)?);
        if sub_len < DMAR_SUBTABLE_HEADER_LEN {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                format!("subtable type {sub_type} length {sub_len} is shorter than header"),
            ));
        }
        let end = offset
            .checked_add(sub_len)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| {
                DmaRemapError::new(
                    "DMAR",
                    Some(offset),
                    format!("subtable type {sub_type} length {sub_len} extends past table end"),
                )
            })?;

        match sub_type {
            DMAR_TYPE_DRHD => {
                parse_drhd(bytes, offset, end, &mut table.drhds, &mut include_all_segments)?
            }
            DMAR_TYPE_RMRR => parse_rmrr(bytes, offset, end, &mut table.rmrrs)?,
            DMAR_TYPE_ATSR => parse_atsr(bytes, offset, end)?,
            DMAR_TYPE_RHSA => parse_rhsa(bytes, offset, end)?,
            DMAR_TYPE_ANDD => parse_andd(bytes, offset, end, &mut table)?,
            DMAR_TYPE_SATC => parse_satc(bytes, offset, end)?,
            DMAR_TYPE_SIDP => parse_sidp(bytes, offset, end)?,
            _ => {
                return Err(DmaRemapError::new(
                    "DMAR",
                    Some(offset),
                    format!("unknown DMAR subtable type {sub_type}"),
                ));
            }
        }
        offset = end;
    }

    validate_andd_references(&table)?;
    Ok(table)
}

fn parse_drhd(
    bytes: &[u8],
    offset: usize,
    end: usize,
    drhds: &mut Vec<DrhdUnit>,
    include_all_segments: &mut Vec<u16>,
) -> Result<(), DmaRemapError> {
    if end - offset < DRHD_MIN_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            "DRHD subtable is truncated",
        ));
    }
    let flags = read_u8("DMAR", bytes, offset + 4)?;
    if flags & !DRHD_FLAG_INCLUDE_PCI_ALL != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 4),
            format!("DRHD has reserved flag bits set ({flags:#x})"),
        ));
    }
    let size = read_u8("DMAR", bytes, offset + 5)?;
    if size >= 64 {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 5),
            format!("DRHD register size exponent {size} is out of range"),
        ));
    }
    let segment = read_u16("DMAR", bytes, offset + 6)?;
    let register_base_address = read_u64("DMAR", bytes, offset + 8)?;
    if register_base_address == 0 || register_base_address & PAGE_OFFSET_MASK != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 8),
            format!("DRHD register base address {register_base_address:#x} is not non-zero 4K-aligned"),
        ));
    }
    let include_all = flags & DRHD_FLAG_INCLUDE_PCI_ALL != 0;
    if include_all {
        if include_all_segments.contains(&segment) {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                format!("duplicate INCLUDE_PCI_ALL DRHD for PCI segment {segment}"),
            ));
        }
        include_all_segments.push(segment);
    }
    let scopes = parse_device_scopes(bytes, offset + DRHD_MIN_LEN, end)?;
    drhds.push(DrhdUnit {
        offset,
        segment,
        register_base_address,
        include_all,
        scopes,
    });
    Ok(())
}

fn parse_rmrr(
    bytes: &[u8],
    offset: usize,
    end: usize,
    rmrrs: &mut Vec<RmrrUnit>,
) -> Result<(), DmaRemapError> {
    if end - offset < RMRR_MIN_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            "RMRR subtable is truncated",
        ));
    }
    let segment = read_u16("DMAR", bytes, offset + 6)?;
    let base = read_u64("DMAR", bytes, offset + 8)?;
    let limit = read_u64("DMAR", bytes, offset + 16)?;
    if base > limit || base & PAGE_OFFSET_MASK != 0 || limit & PAGE_OFFSET_MASK != PAGE_OFFSET_MASK {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 8),
            format!("RMRR range {base:#x}..={limit:#x} is invalid or not 4K-aligned"),
        ));
    }
    let scopes = parse_device_scopes(bytes, offset + RMRR_MIN_LEN, end)?;
    rmrrs.push(RmrrUnit {
        offset,
        segment,
        scopes,
    });
    Ok(())
}

fn parse_atsr(bytes: &[u8], offset: usize, end: usize) -> Result<(), DmaRemapError> {
    if end - offset < ATSR_MIN_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            "ATSR subtable is truncated",
        ));
    }
    let _ = parse_device_scopes(bytes, offset + ATSR_MIN_LEN, end)?;
    Ok(())
}

fn parse_rhsa(bytes: &[u8], offset: usize, end: usize) -> Result<(), DmaRemapError> {
    if end - offset != RHSA_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            format!("RHSA subtable length {} must equal {RHSA_LEN}", end - offset),
        ));
    }
    let base = read_u64("DMAR", bytes, offset + 8)?;
    if base == 0 || base & PAGE_OFFSET_MASK != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 8),
            format!("RHSA register base address {base:#x} is not non-zero 4K-aligned"),
        ));
    }
    Ok(())
}

fn parse_andd(
    bytes: &[u8],
    offset: usize,
    end: usize,
    table: &mut DmarTable,
) -> Result<(), DmaRemapError> {
    if end - offset < ANDD_MIN_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            "ANDD subtable is truncated",
        ));
    }
    let device_number = read_u8("DMAR", bytes, offset + 7)?;
    let (raw_name, _) = read_nul_terminated_ascii("DMAR", bytes, offset + 8, end)?;
    let normalized = normalize_acpi_path(&raw_name).map_err(|reason| {
        DmaRemapError::new(
            "DMAR",
            Some(offset + 8),
            format!("invalid ANDD ACPI object name '{raw_name}': {reason}"),
        )
    })?;
    if table.andds.contains_key(&device_number) {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 7),
            format!("duplicate ANDD device number {device_number}"),
        ));
    }
    if table.andd_paths.contains(&normalized) {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset + 8),
            format!("duplicate ANDD ACPI object path '{normalized}'"),
        ));
    }
    table.andd_paths.push(normalized.clone());
    table.andds.insert(device_number, normalized);
    Ok(())
}

fn parse_satc(bytes: &[u8], offset: usize, end: usize) -> Result<(), DmaRemapError> {
    if end - offset < SATC_MIN_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            "SATC subtable is truncated",
        ));
    }
    let _ = parse_device_scopes(bytes, offset + SATC_MIN_LEN, end)?;
    Ok(())
}

fn parse_sidp(bytes: &[u8], offset: usize, end: usize) -> Result<(), DmaRemapError> {
    if end - offset < SIDP_MIN_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            Some(offset),
            "SIDP subtable is truncated",
        ));
    }
    let _ = parse_device_scopes(bytes, offset + SIDP_MIN_LEN, end)?;
    Ok(())
}

fn parse_device_scopes(
    bytes: &[u8],
    mut offset: usize,
    end: usize,
) -> Result<Vec<DeviceScope>, DmaRemapError> {
    let mut scopes = Vec::new();
    while offset < end {
        if end - offset < DEVICE_SCOPE_HEADER_LEN {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                "device scope header is truncated",
            ));
        }
        let scope_type = read_u8("DMAR", bytes, offset)?;
        let scope_len = usize::from(read_u8("DMAR", bytes, offset + 1)?);
        let enumeration_id = read_u8("DMAR", bytes, offset + 4)?;
        let start_bus = read_u8("DMAR", bytes, offset + 5)?;
        if scope_len < DEVICE_SCOPE_HEADER_LEN || offset + scope_len > end {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                format!("device scope length {scope_len} is out of bounds"),
            ));
        }
        if !matches!(
            scope_type,
            SCOPE_ENDPOINT | SCOPE_BRIDGE | SCOPE_IOAPIC | SCOPE_HPET | SCOPE_NAMESPACE
        ) {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                format!("unsupported or reserved DMAR device scope type {scope_type}"),
            ));
        }
        let path_bytes = scope_len - DEVICE_SCOPE_HEADER_LEN;
        if path_bytes == 0 || path_bytes % 2 != 0 {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset + 1),
                format!("device scope type {scope_type} has invalid path byte length {path_bytes}"),
            ));
        }
        let path_len = path_bytes / 2;
        let mut path = Vec::with_capacity(path_len);
        for step in 0..path_len {
            let entry_offset = offset + DEVICE_SCOPE_HEADER_LEN + step * 2;
            let device = read_u8("DMAR", bytes, entry_offset)?;
            let function = read_u8("DMAR", bytes, entry_offset + 1)?;
            if device >= 32 || function >= 8 {
                return Err(DmaRemapError::new(
                    "DMAR",
                    Some(entry_offset),
                    format!("device scope path contains invalid dev:fn {device:#x}.{function}"),
                ));
            }
            path.push((device, function));
        }
        scopes.push(DeviceScope {
            scope_type,
            enumeration_id,
            start_bus,
            path,
        });
        offset += scope_len;
    }
    Ok(scopes)
}

fn validate_andd_references(table: &DmarTable) -> Result<(), DmaRemapError> {
    for drhd in &table.drhds {
        validate_scope_andd_refs("DRHD", drhd.offset, &drhd.scopes, &table.andds)?;
    }
    for rmrr in &table.rmrrs {
        validate_scope_andd_refs("RMRR", rmrr.offset, &rmrr.scopes, &table.andds)?;
    }
    Ok(())
}

fn validate_scope_andd_refs(
    kind: &str,
    offset: usize,
    scopes: &[DeviceScope],
    andds: &BTreeMap<u8, String>,
) -> Result<(), DmaRemapError> {
    for scope in scopes {
        if scope.scope_type == SCOPE_NAMESPACE && !andds.contains_key(&scope.enumeration_id) {
            return Err(DmaRemapError::new(
                "DMAR",
                Some(offset),
                format!(
                    "{kind} namespace scope references unknown ANDD device number {}",
                    scope.enumeration_id
                ),
            ));
        }
    }
    Ok(())
}

fn match_drhd_pci_scopes(drhd: &DrhdUnit, full_chain: &[PciAddress]) -> Option<DmarMatchScope> {
    let mut matched = None;
    for scope in &drhd.scopes {
        if !scope_matches_pci(scope, full_chain) {
            continue;
        }
        match scope.scope_type {
            SCOPE_ENDPOINT => return Some(DmarMatchScope::PciEndpoint),
            SCOPE_BRIDGE => matched = Some(DmarMatchScope::PciBridgeSubHierarchy),
            _ => {}
        }
    }
    matched
}

fn scope_matches_pci(scope: &DeviceScope, full_chain: &[PciAddress]) -> bool {
    if scope.start_bus != full_chain[0].bus() {
        return false;
    }
    match scope.scope_type {
        SCOPE_ENDPOINT => {
            scope.path.len() == full_chain.len() && path_prefix_matches(&scope.path, full_chain)
        }
        SCOPE_BRIDGE => {
            scope.path.len() <= full_chain.len() && path_prefix_matches(&scope.path, full_chain)
        }
        _ => false,
    }
}

fn path_prefix_matches(scope_path: &[(u8, u8)], full_chain: &[PciAddress]) -> bool {
    scope_path
        .iter()
        .zip(full_chain.iter())
        .all(|(&(device, function), addr)| addr.device() == device && addr.function() == function)
}
