//! Strict Intel DMA Remapping (DMAR) parser and matcher.
//!
//! Conforms to the Intel VT-d specification (DRHD, RMRR, ATSR, RHSA, ANDD,
//! SATC, SIDP, Device Scope) and Linux v6.12 scope matching semantics. No raw
//! physical/virtual addresses are retained in match results or error messages.

use alloc::{collections::BTreeMap, string::String, vec::Vec};

use super::{DmaRemapError, normalize_acpi_path, read_cstr_ascii, read_u8, read_u16, read_u64};
use crate::probe::pci::PciAddress;

const DMAR_HEADER_LEN: usize = 48;
const SUBTABLE_HEADER_LEN: usize = 4;
const DRHD_MIN_LEN: usize = 16;
const RMRR_MIN_LEN: usize = 24;
const ATSR_MIN_LEN: usize = 8;
const RHSA_LEN: usize = 20;
const ANDD_MIN_LEN: usize = 9;
const SATC_MIN_LEN: usize = 8;
const SIDP_MIN_LEN: usize = 8;
const SCOPE_HEADER_LEN: usize = 6;

const TYPE_DRHD: u16 = 0;
const TYPE_RMRR: u16 = 1;
const TYPE_ATSR: u16 = 2;
const TYPE_RHSA: u16 = 3;
const TYPE_ANDD: u16 = 4;
const TYPE_SATC: u16 = 5;
const TYPE_SIDP: u16 = 6;

const DRHD_INCLUDE_PCI_ALL: u8 = 1;
const ATSR_ALL_PORTS: u8 = 1;
const SATC_ATC_REQUIRED: u8 = 1;

const SCOPE_ENDPOINT: u8 = 1;
const SCOPE_BRIDGE: u8 = 2;
const SCOPE_IOAPIC: u8 = 3;
const SCOPE_HPET: u8 = 4;
const SCOPE_NAMESPACE: u8 = 5;

const PAGE_MASK: u64 = 0xfff;

/// Parsed Intel DMAR routing table (address-free summary).
#[derive(Debug, Default)]
pub(super) struct DmarTable {
    drhds: Vec<DrhdUnit>,
    andds: BTreeMap<u8, String>,
    andd_paths: Vec<String>,
}

#[derive(Debug)]
struct DrhdUnit {
    segment: u16,
    include_all: bool,
    scopes: Vec<DeviceScope>,
}

#[derive(Debug)]
struct DeviceScope {
    scope_type: u8,
    enumeration_id: u8,
    start_bus: u8,
    path: Vec<(u8, u8)>,
}

/// Matched Intel DMAR scope summary without physical addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DmarMatch {
    pub(super) segment: u16,
    pub(super) scope: DmarMatchScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DmarMatchScope {
    IncludePciAll,
    PciEndpoint,
    PciBridgeSubHierarchy,
    AcpiNamespaceDevice,
}

impl DmarTable {
    /// Matches a validated PCI chain `[bridges..., endpoint]` against DRHDs.
    pub(super) fn match_pci(
        &self,
        address: PciAddress,
        chain: &[PciAddress],
        known_root_buses: &[u8],
    ) -> Result<Option<DmarMatch>, DmaRemapError> {
        let mut explicit: Option<(usize, DmarMatchScope)> = None;
        for (idx, drhd) in self.drhds.iter().enumerate() {
            if drhd.segment != address.segment() {
                continue;
            }
            if let Some(scope) = match_drhd_pci_scopes(drhd, chain) {
                if explicit.is_some_and(|(prev, _)| prev != idx) {
                    return Err(DmaRemapError::new(
                        "DMAR",
                        "conflict",
                        "PCI requester matches multiple DRHD units",
                    ));
                }
                explicit = Some((idx, scope));
            }
        }
        if let Some((_, scope)) = explicit {
            return Ok(Some(DmarMatch {
                segment: address.segment(),
                scope,
            }));
        }

        let start_bus = chain[0].bus();
        if !known_root_buses.contains(&start_bus)
            && self.drhds.iter().any(|drhd| {
                drhd.segment == address.segment()
                    && drhd.scopes.iter().any(|s| {
                        matches!(s.scope_type, SCOPE_ENDPOINT | SCOPE_BRIDGE)
                            && s.start_bus < start_bus
                    })
            })
        {
            return Err(DmaRemapError::new(
                "DMAR",
                "bridge_path",
                "incomplete PCI bridge path cannot rule out lower-bus DRHD scope",
            ));
        }

        if self
            .drhds
            .iter()
            .any(|drhd| drhd.segment == address.segment() && drhd.include_all)
        {
            return Ok(Some(DmarMatch {
                segment: address.segment(),
                scope: DmarMatchScope::IncludePciAll,
            }));
        }
        Ok(None)
    }

    /// Matches a normalized ACPI namespace path against DRHD namespace scopes.
    pub(super) fn match_device(&self, path: &str) -> Result<Option<DmarMatch>, DmaRemapError> {
        let mut matched: Option<usize> = None;
        for (idx, drhd) in self.drhds.iter().enumerate() {
            let hit = drhd.scopes.iter().any(|s| {
                s.scope_type == SCOPE_NAMESPACE
                    && self.andds.get(&s.enumeration_id).is_some_and(|p| p == path)
            });
            if !hit {
                continue;
            }
            if matched.is_some_and(|prev| prev != idx) {
                return Err(DmaRemapError::new(
                    "DMAR",
                    "conflict",
                    "ACPI device matches multiple DRHD units",
                ));
            }
            matched = Some(idx);
        }
        Ok(matched.map(|idx| DmarMatch {
            segment: self.drhds[idx].segment,
            scope: DmarMatchScope::AcpiNamespaceDevice,
        }))
    }
}

/// Parses and validates a DMAR table directly from its borrowed slice.
pub(super) fn parse_dmar(bytes: &[u8]) -> Result<DmarTable, DmaRemapError> {
    if bytes.len() < DMAR_HEADER_LEN {
        return Err(DmaRemapError::new(
            "DMAR",
            "truncated",
            "table shorter than DMAR header",
        ));
    }

    let mut table = DmarTable::default();
    let mut include_all_segments = Vec::new();
    let mut rmrr_ns_refs = Vec::new();
    let mut offset = DMAR_HEADER_LEN;

    while offset < bytes.len() {
        if bytes.len() - offset < SUBTABLE_HEADER_LEN {
            return Err(DmaRemapError::new(
                "DMAR",
                "truncated",
                "trailing bytes cannot hold subtable header",
            ));
        }
        let sub_type = read_u16("DMAR", bytes, offset)?;
        let sub_len = usize::from(read_u16("DMAR", bytes, offset + 2)?);
        let end = offset
            .checked_add(sub_len)
            .filter(|&end| sub_len >= SUBTABLE_HEADER_LEN && end <= bytes.len())
            .ok_or_else(|| DmaRemapError::new("DMAR", "bounds", "invalid subtable length"))?;

        match sub_type {
            TYPE_DRHD => parse_drhd(
                bytes,
                offset,
                end,
                &mut table.drhds,
                &mut include_all_segments,
            )?,
            TYPE_RMRR => parse_rmrr(bytes, offset, end, &mut rmrr_ns_refs)?,
            TYPE_ATSR => parse_flagged_scopes(bytes, offset, end, ATSR_MIN_LEN, ATSR_ALL_PORTS)?,
            TYPE_RHSA => parse_rhsa(bytes, offset, end)?,
            TYPE_ANDD => parse_andd(bytes, offset, end, &mut table)?,
            TYPE_SATC => parse_flagged_scopes(bytes, offset, end, SATC_MIN_LEN, SATC_ATC_REQUIRED)?,
            TYPE_SIDP => parse_flagged_scopes(bytes, offset, end, SIDP_MIN_LEN, 0)?,
            _ => {
                return Err(DmaRemapError::new(
                    "DMAR",
                    "unknown",
                    "unknown DMAR subtable type",
                ));
            }
        }
        offset = end;
    }

    for drhd in &table.drhds {
        for scope in &drhd.scopes {
            if scope.scope_type == SCOPE_NAMESPACE
                && !table.andds.contains_key(&scope.enumeration_id)
            {
                return Err(DmaRemapError::new(
                    "DMAR",
                    "reference",
                    "DRHD namespace scope references missing ANDD entry",
                ));
            }
        }
    }
    for enum_id in rmrr_ns_refs {
        if !table.andds.contains_key(&enum_id) {
            return Err(DmaRemapError::new(
                "DMAR",
                "reference",
                "RMRR namespace scope references missing ANDD entry",
            ));
        }
    }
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
        return Err(DmaRemapError::new("DMAR", "truncated", "DRHD truncated"));
    }
    let flags = read_u8("DMAR", bytes, offset + 4)?;
    if flags & !DRHD_INCLUDE_PCI_ALL != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            "flags",
            "DRHD reserved flag set",
        ));
    }
    if read_u8("DMAR", bytes, offset + 5)? >= 64 {
        return Err(DmaRemapError::new(
            "DMAR",
            "field",
            "DRHD size exponent out of range",
        ));
    }
    let segment = read_u16("DMAR", bytes, offset + 6)?;
    let base = read_u64("DMAR", bytes, offset + 8)?;
    if base == 0 || base & PAGE_MASK != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            "alignment",
            "DRHD register base must be non-zero and 4K-aligned",
        ));
    }
    let include_all = flags & DRHD_INCLUDE_PCI_ALL != 0;
    if include_all {
        if include_all_segments.contains(&segment) {
            return Err(DmaRemapError::new(
                "DMAR",
                "conflict",
                "duplicate INCLUDE_PCI_ALL DRHD in segment",
            ));
        }
        include_all_segments.push(segment);
    }
    drhds.push(DrhdUnit {
        segment,
        include_all,
        scopes: parse_scopes(bytes, offset + DRHD_MIN_LEN, end)?,
    });
    Ok(())
}

fn parse_rmrr(
    bytes: &[u8],
    offset: usize,
    end: usize,
    ns_refs: &mut Vec<u8>,
) -> Result<(), DmaRemapError> {
    if end - offset < RMRR_MIN_LEN {
        return Err(DmaRemapError::new("DMAR", "truncated", "RMRR truncated"));
    }
    let base = read_u64("DMAR", bytes, offset + 8)?;
    let limit = read_u64("DMAR", bytes, offset + 16)?;
    if base > limit || base & PAGE_MASK != 0 || limit & PAGE_MASK != PAGE_MASK {
        return Err(DmaRemapError::new(
            "DMAR",
            "range",
            "RMRR range invalid or not 4K-aligned",
        ));
    }
    for scope in parse_scopes(bytes, offset + RMRR_MIN_LEN, end)? {
        if scope.scope_type == SCOPE_NAMESPACE {
            ns_refs.push(scope.enumeration_id);
        }
    }
    Ok(())
}

fn parse_flagged_scopes(
    bytes: &[u8],
    offset: usize,
    end: usize,
    min_len: usize,
    allowed_flags: u8,
) -> Result<(), DmaRemapError> {
    if end - offset < min_len {
        return Err(DmaRemapError::new(
            "DMAR",
            "truncated",
            "subtable truncated",
        ));
    }
    if allowed_flags != 0 && read_u8("DMAR", bytes, offset + 4)? & !allowed_flags != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            "flags",
            "DMAR subtable reserved flag set",
        ));
    }
    let _ = parse_scopes(bytes, offset + min_len, end)?;
    Ok(())
}

fn parse_rhsa(bytes: &[u8], offset: usize, end: usize) -> Result<(), DmaRemapError> {
    if end - offset != RHSA_LEN {
        return Err(DmaRemapError::new("DMAR", "bounds", "invalid RHSA length"));
    }
    let base = read_u64("DMAR", bytes, offset + 8)?;
    if base == 0 || base & PAGE_MASK != 0 {
        return Err(DmaRemapError::new(
            "DMAR",
            "alignment",
            "RHSA register base must be non-zero and 4K-aligned",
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
        return Err(DmaRemapError::new("DMAR", "truncated", "ANDD truncated"));
    }
    let device_number = read_u8("DMAR", bytes, offset + 7)?;
    let (raw_name, _) = read_cstr_ascii("DMAR", bytes, offset + 8, end)?;
    let normalized = normalize_acpi_path(raw_name)
        .map_err(|_| DmaRemapError::new("DMAR", "string", "invalid ANDD ACPI path"))?;
    if table.andds.contains_key(&device_number) || table.andd_paths.contains(&normalized) {
        return Err(DmaRemapError::new(
            "DMAR",
            "duplicate",
            "duplicate ANDD device number or ACPI path",
        ));
    }
    table.andd_paths.push(normalized.clone());
    table.andds.insert(device_number, normalized);
    Ok(())
}

fn parse_scopes(
    bytes: &[u8],
    mut offset: usize,
    end: usize,
) -> Result<Vec<DeviceScope>, DmaRemapError> {
    let mut scopes = Vec::new();
    while offset < end {
        if end - offset < SCOPE_HEADER_LEN {
            return Err(DmaRemapError::new(
                "DMAR",
                "truncated",
                "device scope header truncated",
            ));
        }
        let scope_type = read_u8("DMAR", bytes, offset)?;
        let scope_len = usize::from(read_u8("DMAR", bytes, offset + 1)?);
        let enumeration_id = read_u8("DMAR", bytes, offset + 4)?;
        let start_bus = read_u8("DMAR", bytes, offset + 5)?;
        if scope_len < SCOPE_HEADER_LEN || offset + scope_len > end {
            return Err(DmaRemapError::new(
                "DMAR",
                "bounds",
                "device scope length out of bounds",
            ));
        }
        if !matches!(
            scope_type,
            SCOPE_ENDPOINT | SCOPE_BRIDGE | SCOPE_IOAPIC | SCOPE_HPET | SCOPE_NAMESPACE
        ) {
            return Err(DmaRemapError::new(
                "DMAR",
                "unknown",
                "reserved or unknown device scope type",
            ));
        }
        let path_bytes = scope_len - SCOPE_HEADER_LEN;
        if path_bytes == 0 || path_bytes % 2 != 0 {
            return Err(DmaRemapError::new(
                "DMAR",
                "bounds",
                "invalid device scope path length",
            ));
        }
        let mut path = Vec::with_capacity(path_bytes / 2);
        for step in 0..(path_bytes / 2) {
            let entry = offset + SCOPE_HEADER_LEN + step * 2;
            let device = read_u8("DMAR", bytes, entry)?;
            let function = read_u8("DMAR", bytes, entry + 1)?;
            if device >= 32 || function >= 8 {
                return Err(DmaRemapError::new(
                    "DMAR",
                    "field",
                    "invalid device/function in scope path",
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

fn match_drhd_pci_scopes(drhd: &DrhdUnit, chain: &[PciAddress]) -> Option<DmarMatchScope> {
    let mut matched = None;
    for scope in &drhd.scopes {
        if !scope_matches_pci(scope, chain) {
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

fn scope_matches_pci(scope: &DeviceScope, chain: &[PciAddress]) -> bool {
    if scope.start_bus != chain[0].bus() {
        return false;
    }
    let len_ok = match scope.scope_type {
        SCOPE_ENDPOINT => scope.path.len() == chain.len(),
        SCOPE_BRIDGE => scope.path.len() <= chain.len(),
        _ => false,
    };
    len_ok
        && scope
            .path
            .iter()
            .zip(chain.iter())
            .all(|(&(dev, fun), addr)| addr.device() == dev && addr.function() == fun)
}
