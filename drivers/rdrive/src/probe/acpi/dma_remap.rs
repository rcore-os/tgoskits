//! ACPI DMA remapping table validation and per-requester route matching.
//!
//! This module parses Intel DMAR and ARM IORT tables strictly, records the
//! result once during [`System`] initialization, and refuses to downgrade
//! corrupted, conflicting, or unsupported remapping routes to direct DMA.
//!
//! Present ACPI remapping tables whose matching or driver support is not yet
//! implemented (IVRS, VIOT, RIMT, IOVT) are validated at the SDT header and
//! checksum level and reported as [`OnProbeError::Unsupported`] rather than
//! silently accepted as untranslated.

mod dmar;
mod iort;

#[cfg(test)]
mod tests;

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::{fmt, mem::size_of};

use acpi::{AcpiTables, PhysicalMapping, sdt::SdtHeader};
use log::warn;

use self::{
    dmar::{DmarMatch, DmarTable},
    iort::{IortMatch, IortSmmuKind, IortTable},
};
use super::{AcpiHandler, System};
use crate::probe::{OnProbeError, pci::PciAddress};

const DMAR_SIGNATURE: [u8; 4] = *b"DMAR";
const IORT_SIGNATURE: [u8; 4] = *b"IORT";
const IVRS_SIGNATURE: [u8; 4] = *b"IVRS";
const VIOT_SIGNATURE: [u8; 4] = *b"VIOT";
const RIMT_SIGNATURE: [u8; 4] = *b"RIMT";
const IOVT_SIGNATURE: [u8; 4] = *b"IOVT";

/// Parsed ACPI DMA remapping state retained by [`System`].
#[derive(Debug, Default)]
pub(super) struct AcpiDmaRemap {
    dmar: Option<DmarTable>,
    iort: Option<IortTable>,
    unsupported_tables: Vec<UnsupportedRemapTable>,
}

/// Metadata for a present remapping table whose format is not yet supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnsupportedRemapTable {
    signature: [u8; 4],
    revision: u8,
    phys_address: usize,
    length: u32,
}

/// Validation failure reported while parsing ACPI DMA remapping tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DmaRemapError {
    table: &'static str,
    offset: Option<usize>,
    detail: String,
}

impl DmaRemapError {
    fn new(table: &'static str, offset: Option<usize>, detail: impl Into<String>) -> Self {
        Self {
            table,
            offset,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for DmaRemapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.offset {
            Some(offset) => write!(f, "ACPI {}+{offset:#x}: {}", self.table, self.detail),
            None => write!(f, "ACPI {}: {}", self.table, self.detail),
        }
    }
}

/// Resolved ACPI DMA remapping requirement for a single requester.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AcpiDmaRoute {
    /// No present ACPI remapping table matches this requester.
    NotTranslated,
    /// The requester falls under an Intel DMAR DRHD unit.
    Dmar(DmarMatch),
    /// The requester maps to an ARM IORT SMMU node.
    Iort(IortMatch),
}

impl System {
    /// Checks whether a PCI endpoint requires ACPI DMA remapping.
    ///
    /// Returns `Ok(())` only when all present remapping tables are valid and
    /// none of them covers `address` (given its `bridges` path from the root
    /// bus down to the immediate parent bridge).
    ///
    /// # Errors
    ///
    /// Returns [`OnProbeError::Other`] when a remapping table is corrupt or
    /// conflicting, when `address`/`bridges` are malformed, or when missing
    /// bridge context prevents ruling out a DMAR sub-hierarchy scope.
    ///
    /// Returns [`OnProbeError::Unsupported`] when the requester requires
    /// translation (or an unsupported remapping table is present) and no
    /// ACPI IOMMU backend is available for it.
    pub fn check_pci_dma_route(
        &self,
        address: PciAddress,
        bridges: &[PciAddress],
    ) -> Result<(), OnProbeError> {
        let route = self.resolve_pci_dma_route(address, bridges)?;
        require_untranslated_or_backend(&format_args!("PCI {address}"), &route)
    }

    /// Checks whether a platform device identified by its full ACPI namespace
    /// `path` requires ACPI DMA remapping.
    ///
    /// Returns `Ok(())` only when all present remapping tables are valid and
    /// none of them covers `path`.
    ///
    /// # Errors
    ///
    /// Returns [`OnProbeError::Other`] when a remapping table is corrupt or
    /// conflicting, or when `path` is not a valid absolute ACPI namespace path.
    ///
    /// Returns [`OnProbeError::Unsupported`] when the requester requires
    /// translation (or an unsupported remapping table is present) and no
    /// ACPI IOMMU backend is available for it.
    pub fn check_device_dma_route(&self, path: &str) -> Result<(), OnProbeError> {
        let route = self.resolve_device_dma_route(path)?;
        require_untranslated_or_backend(&format_args!("ACPI device {path}"), &route)
    }

    /// Resolves the firmware DMA remapping facts for a PCI endpoint.
    pub(crate) fn resolve_pci_dma_route(
        &self,
        address: PciAddress,
        bridges: &[PciAddress],
    ) -> Result<AcpiDmaRoute, OnProbeError> {
        let remap = self
            .dma_remap
            .as_ref()
            .map_err(|err| OnProbeError::other(format!("PCI {address}: {err}")))?;
        let full_chain = validate_pci_chain(address, bridges)?;
        let rid = pci_requester_id(address);
        let root_buses = self.known_root_buses(address.segment());

        let dmar_match = match &remap.dmar {
            Some(dmar) => dmar
                .match_pci(address, &full_chain, &root_buses)
                .map_err(|err| OnProbeError::other(format!("PCI {address} (RID {rid:#06x}): {err}")))?,
            None => None,
        };
        let iort_match = match &remap.iort {
            Some(iort) => iort
                .match_pci(address.segment(), rid)
                .map_err(|err| OnProbeError::other(format!("PCI {address} (RID {rid:#06x}): {err}")))?,
            None => None,
        };

        select_route(
            &format_args!("PCI {address} (RID {rid:#06x})"),
            dmar_match,
            iort_match,
            &remap.unsupported_tables,
        )
    }

    /// Resolves the firmware DMA remapping facts for an ACPI namespace device.
    pub(crate) fn resolve_device_dma_route(
        &self,
        path: &str,
    ) -> Result<AcpiDmaRoute, OnProbeError> {
        let remap = self
            .dma_remap
            .as_ref()
            .map_err(|err| OnProbeError::other(format!("ACPI device {path}: {err}")))?;
        let normalized = normalize_acpi_path(path).map_err(|reason| {
            OnProbeError::other(format!("invalid ACPI device path '{path}': {reason}"))
        })?;

        let dmar_match = match &remap.dmar {
            Some(dmar) => dmar
                .match_device(&normalized)
                .map_err(|err| OnProbeError::other(format!("ACPI device {path}: {err}")))?,
            None => None,
        };
        let iort_match = match &remap.iort {
            Some(iort) => iort
                .match_device(&normalized)
                .map_err(|err| OnProbeError::other(format!("ACPI device {path}: {err}")))?,
            None => None,
        };

        select_route(
            &format_args!("ACPI device {path}"),
            dmar_match,
            iort_match,
            &remap.unsupported_tables,
        )
    }

    fn known_root_buses(&self, segment: u16) -> Vec<u8> {
        let mut buses = Vec::new();
        for region in &self.ecam_regions {
            if region.segment_group == segment && !buses.contains(&region.bus_start) {
                buses.push(region.bus_start);
            }
        }
        if let Some(pci) = &self.pci {
            for root in &pci.roots {
                if root.segment == segment && !buses.contains(&root.bus) {
                    buses.push(root.bus);
                }
            }
        }
        buses
    }
}

/// Parses and validates all DMA remapping tables found in `tables`.
pub(super) fn parse_tables(
    tables: &AcpiTables<AcpiHandler>,
    handler: &AcpiHandler,
) -> Result<AcpiDmaRemap, DmaRemapError> {
    let mut remap = AcpiDmaRemap::default();
    for phys_address in tables.table_entries() {
        if phys_address == 0 {
            continue;
        }
        // SAFETY: `phys_address` comes from the active RSDT/XSDT entry list,
        // and `handler` provides permanent immutable firmware mappings.
        let sig_map = unsafe { PhysicalMapping::<_, [u8; 4]>::new(phys_address, 4, handler) };
        let signature = *sig_map;
        drop(sig_map);
        match signature {
            DMAR_SIGNATURE => {
                if remap.dmar.is_some() {
                    return Err(DmaRemapError::new(
                        "DMAR",
                        None,
                        "duplicate DMAR table is not allowed",
                    ));
                }
                let bytes = read_sdt_bytes("DMAR", phys_address, handler)?;
                remap.dmar = Some(dmar::parse_dmar(&bytes)?);
            }
            IORT_SIGNATURE => {
                if remap.iort.is_some() {
                    return Err(DmaRemapError::new(
                        "IORT",
                        None,
                        "duplicate IORT table is not allowed",
                    ));
                }
                let bytes = read_sdt_bytes("IORT", phys_address, handler)?;
                remap.iort = Some(iort::parse_iort(&bytes)?);
            }
            IVRS_SIGNATURE | VIOT_SIGNATURE | RIMT_SIGNATURE | IOVT_SIGNATURE => {
                let name = signature_name(signature);
                let bytes = read_sdt_bytes(name, phys_address, handler)?;
                remap.unsupported_tables.push(UnsupportedRemapTable {
                    signature,
                    revision: bytes[8],
                    phys_address,
                    length: bytes.len() as u32,
                });
            }
            _ => {}
        }
    }
    Ok(remap)
}

fn require_untranslated_or_backend(
    requester: &fmt::Arguments<'_>,
    route: &AcpiDmaRoute,
) -> Result<(), OnProbeError> {
    match route {
        AcpiDmaRoute::NotTranslated => Ok(()),
        AcpiDmaRoute::Dmar(matched) => {
            warn!(
                "{requester} matches ACPI DMAR DRHD (segment={}, reg_base={:#x}, include_all={}, \
                 scope={:?}, rmrr_count={}, haw={})",
                matched.segment,
                matched.register_base_address,
                matched.include_all,
                matched.scope,
                matched.rmrr_count,
                matched.host_address_width
            );
            Err(OnProbeError::Unsupported(
                "ACPI DMAR requires DMA translation, but no Intel VT-d driver is available",
            ))
        }
        AcpiDmaRoute::Iort(matched) => {
            warn!(
                "{requester} matches ACPI IORT {:?} (node_offset={:#x}, model={}, base={:#x}, \
                 output_id={:#x}, id_count={}, single_mapping={}, mem_props={:#x}, \
                 addr_limit={}, smmu_flags={:#x})",
                matched.smmu_kind,
                matched.node_offset,
                matched.model,
                matched.base_address,
                matched.output_id,
                matched.id_count,
                matched.single_mapping,
                matched.memory_properties,
                matched.memory_address_limit,
                matched.smmu_flags
            );
            match matched.smmu_kind {
                IortSmmuKind::SmmuV3 => Err(OnProbeError::Unsupported(
                    "ACPI IORT SMMUv3 requires DMA translation, but the existing arm-smmu-v3 \
                     backend is DT-only",
                )),
                IortSmmuKind::SmmuV1V2 => Err(OnProbeError::Unsupported(
                    "ACPI IORT SMMUv1/v2 requires DMA translation, but no SMMUv1/v2 driver is \
                     available",
                )),
            }
        }
    }
}

fn select_route(
    requester: &fmt::Arguments<'_>,
    dmar_match: Option<DmarMatch>,
    iort_match: Option<IortMatch>,
    unsupported_tables: &[UnsupportedRemapTable],
) -> Result<AcpiDmaRoute, OnProbeError> {
    if let (Some(_), Some(_)) = (&dmar_match, &iort_match) {
        return Err(OnProbeError::other(format!(
            "{requester} matches both DMAR and IORT translation routes"
        )));
    }
    if let Some(matched) = dmar_match {
        return Ok(AcpiDmaRoute::Dmar(matched));
    }
    if let Some(matched) = iort_match {
        return Ok(AcpiDmaRoute::Iort(matched));
    }
    if let Some(table) = unsupported_tables.first() {
        let name = signature_name(table.signature);
        warn!(
            "{requester} cannot be proved untranslated while ACPI {name} (rev={}, phys={:#x}, \
             len={}) is present",
            table.revision, table.phys_address, table.length
        );
        return Err(OnProbeError::Unsupported(unsupported_table_message(
            table.signature,
        )));
    }
    Ok(AcpiDmaRoute::NotTranslated)
}

fn unsupported_table_message(signature: [u8; 4]) -> &'static str {
    match &signature {
        b"IVRS" => "ACPI IVRS table is present, but AMD-Vi routing and driver are not supported",
        b"VIOT" => "ACPI VIOT table is present, but VirtIO IOMMU ACPI routing is not supported",
        b"RIMT" => "ACPI RIMT table is present, but RISC-V IOMMU ACPI routing is not supported",
        b"IOVT" => "ACPI IOVT table is present, but LoongArch IOMMU ACPI routing is not supported",
        _ => "unsupported ACPI DMA remapping table is present",
    }
}

fn read_sdt_bytes(
    table: &'static str,
    phys_address: usize,
    handler: &AcpiHandler,
) -> Result<Vec<u8>, DmaRemapError> {
    let header_len = size_of::<SdtHeader>();
    // SAFETY: `phys_address` is non-null and references an SDT header backed
    // by immutable firmware memory mapped through `handler`.
    let header_map =
        unsafe { PhysicalMapping::<_, SdtHeader>::new(phys_address, header_len, handler) };
    let length = header_map.length as usize;
    drop(header_map);
    if phys_address == 0 {
        return Err(DmaRemapError::new(
            table,
            None,
            "table physical address is null",
        ));
    }
    if length < header_len || length > isize::MAX as usize || phys_address.checked_add(length).is_none()
    {
        return Err(DmaRemapError::new(
            table,
            Some(4),
            format!("invalid SDT length {length}"),
        ));
    }
    // SAFETY: `phys_address` comes from the validated RSDT/XSDT entry list, the
    // checked extent fits a Rust slice without wrapping, and `handler` provides
    // permanent immutable firmware mappings for the duration of this copy.
    let mapping = unsafe { PhysicalMapping::<_, u8>::new(phys_address, length, handler) };
    // SAFETY: `mapping` covers `length` initialized bytes with byte alignment.
    let slice = unsafe { core::slice::from_raw_parts(mapping.as_ptr(), length) };
    let bytes = slice.to_vec();
    let checksum = bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    if checksum != 0 {
        return Err(DmaRemapError::new(
            table,
            Some(9),
            format!("invalid ACPI checksum (sum={checksum:#04x})"),
        ));
    }
    Ok(bytes)
}

fn signature_name(signature: [u8; 4]) -> &'static str {
    match signature {
        IVRS_SIGNATURE => "IVRS",
        VIOT_SIGNATURE => "VIOT",
        RIMT_SIGNATURE => "RIMT",
        IOVT_SIGNATURE => "IOVT",
        _ => "UNKNOWN",
    }
}

fn validate_pci_chain(
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<Vec<PciAddress>, OnProbeError> {
    validate_pci_bdf(address, "endpoint")?;
    let mut chain = Vec::with_capacity(bridges.len() + 1);
    let mut seen_buses = Vec::with_capacity(bridges.len() + 1);
    for (index, &bridge) in bridges.iter().enumerate() {
        validate_pci_bdf(bridge, "bridge")?;
        if bridge.segment() != address.segment() {
            return Err(OnProbeError::other(format!(
                "PCI bridge[{index}] {bridge} segment does not match endpoint {address}"
            )));
        }
        if seen_buses.contains(&bridge.bus()) {
            return Err(OnProbeError::other(format!(
                "PCI bridge path for {address} repeats bus {}",
                bridge.bus()
            )));
        }
        seen_buses.push(bridge.bus());
        chain.push(bridge);
    }
    if seen_buses.contains(&address.bus()) {
        return Err(OnProbeError::other(format!(
            "PCI bridge path for {address} repeats endpoint bus {}",
            address.bus()
        )));
    }
    chain.push(address);
    Ok(chain)
}

fn validate_pci_bdf(address: PciAddress, role: &str) -> Result<(), OnProbeError> {
    if address.device() >= 32 || address.function() >= 8 {
        return Err(OnProbeError::other(format!(
            "invalid PCI {role} address {address}"
        )));
    }
    Ok(())
}

fn pci_requester_id(address: PciAddress) -> u16 {
    (u16::from(address.bus()) << 8)
        | (u16::from(address.device()) << 3)
        | u16::from(address.function())
}

/// Normalizes an absolute ACPI namespace path into canonical 4-character
/// `NameSeg` form (e.g. `\_SB.ETH0` -> `\_SB_.ETH0`).
pub(super) fn normalize_acpi_path(raw: &str) -> Result<String, &'static str> {
    let Some(rest) = raw.strip_prefix('\\') else {
        return Err("path must start with '\\'");
    };
    if rest.is_empty() {
        return Err("root path '\\' does not identify a device");
    }
    let mut normalized = String::from("\\");
    for (index, segment) in rest.split('.').enumerate() {
        if segment.is_empty() || segment.len() > 4 {
            return Err("segment length must be between 1 and 4 characters");
        }
        let bytes = segment.as_bytes();
        if !is_acpi_lead_char(bytes[0]) || !bytes[1..].iter().copied().all(is_acpi_name_char) {
            return Err("segment contains invalid ACPI name characters");
        }
        if index > 0 {
            normalized.push('.');
        }
        for &byte in bytes {
            normalized.push(byte.to_ascii_uppercase() as char);
        }
        for _ in bytes.len()..4 {
            normalized.push('_');
        }
    }
    Ok(normalized)
}

fn is_acpi_lead_char(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_acpi_name_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(super) fn read_u8(
    table: &'static str,
    bytes: &[u8],
    offset: usize,
) -> Result<u8, DmaRemapError> {
    bytes
        .get(offset)
        .copied()
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "unexpected end of table"))
}

pub(super) fn read_u16(
    table: &'static str,
    bytes: &[u8],
    offset: usize,
) -> Result<u16, DmaRemapError> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "offset overflow"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "unexpected end of table"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

pub(super) fn read_u32(
    table: &'static str,
    bytes: &[u8],
    offset: usize,
) -> Result<u32, DmaRemapError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "offset overflow"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "unexpected end of table"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub(super) fn read_u64(
    table: &'static str,
    bytes: &[u8],
    offset: usize,
) -> Result<u64, DmaRemapError> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "offset overflow"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| DmaRemapError::new(table, Some(offset), "unexpected end of table"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

pub(super) fn read_nul_terminated_ascii(
    table: &'static str,
    bytes: &[u8],
    start: usize,
    limit: usize,
) -> Result<(String, usize), DmaRemapError> {
    let region = bytes
        .get(start..limit)
        .ok_or_else(|| DmaRemapError::new(table, Some(start), "string out of bounds"))?;
    let Some(nul_offset) = region.iter().position(|&byte| byte == 0) else {
        return Err(DmaRemapError::new(
            table,
            Some(start),
            "missing NUL terminator in ASCII string",
        ));
    };
    let text = &region[..nul_offset];
    if text.is_empty() || !text.is_ascii() {
        return Err(DmaRemapError::new(
            table,
            Some(start),
            "ACPI object name must be non-empty ASCII",
        ));
    }
    let string = core::str::from_utf8(text)
        .map_err(|_| DmaRemapError::new(table, Some(start), "invalid UTF-8 in ASCII string"))?
        .to_string();
    Ok((string, start + nul_offset + 1))
}
