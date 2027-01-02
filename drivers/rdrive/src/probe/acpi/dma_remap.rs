//! Strict ACPI DMA remapping validation and per-requester route matching.
//!
//! Tables are validated directly from borrowed firmware mappings once during
//! [`System`] initialization without copying whole tables or logging raw
//! physical/virtual addresses.

mod dmar;
mod iort;

#[cfg(test)]
mod tests;

use alloc::{format, string::String, vec::Vec};
use core::{fmt, mem::size_of};

use acpi::{AcpiTables, PhysicalMapping, rsdp::Rsdp, sdt::SdtHeader};
use log::warn;

use self::{
    dmar::{DmarMatch, DmarTable},
    iort::{IortMatch, IortSmmuKind, IortTable, SMMU_V3_GENERIC_MODEL, SMMU_V3_MMIO_SIZE},
};
use super::{AcpiHandler, System};
use crate::probe::{OnProbeError, pci::PciAddress};

const DMAR_SIG: [u8; 4] = *b"DMAR";
const IORT_SIG: [u8; 4] = *b"IORT";
const IVRS_SIG: [u8; 4] = *b"IVRS";
const VIOT_SIG: [u8; 4] = *b"VIOT";
const RIMT_SIG: [u8; 4] = *b"RIMT";
const IOVT_SIG: [u8; 4] = *b"IOVT";

/// Validated ACPI IORT facts for a PCI endpoint routed to a generic Arm SMMUv3.
///
/// Physical addresses are redacted from [`fmt::Debug`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AcpiSmmuV3Route {
    /// Page-aligned MMIO register base address (at least `0x2_0000` bytes).
    pub base_address: u64,
    /// Output StreamID produced by the PCI Root Complex mapping.
    pub stream_id: u32,
    /// True when IORT `Flags.COHACC_OVERRIDE` (bit 0) guarantees coherent table
    /// walks regardless of `IDR0.COHACC`. When false, the backend must verify
    /// `IDR0.COHACC` in hardware before assuming coherent walks.
    pub coherent_walk: bool,
    /// True when the PCI Root Complex `MemoryProperties.CacheCoherency` is 1.
    pub coherent_dma: bool,
    /// PCI Root Complex `MemoryAddressLimit` in bits (`1..=64`).
    pub address_bits: u8,
}

impl fmt::Debug for AcpiSmmuV3Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpiSmmuV3Route")
            .field("base_address", &"<redacted>")
            .field("stream_id", &self.stream_id)
            .field("coherent_walk", &self.coherent_walk)
            .field("coherent_dma", &self.coherent_dma)
            .field("address_bits", &self.address_bits)
            .finish()
    }
}

/// Parsed ACPI DMA remapping state retained by [`System`].
#[derive(Debug, Default)]
pub(super) struct AcpiDmaRemap {
    platform_oem: Option<([u8; 6], [u8; 8])>,
    dmar: Option<DmarTable>,
    iort: Option<IortTable>,
    unsupported: Vec<UnsupportedTable>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnsupportedTable {
    Ivrs,
    Viot,
    Rimt,
    Iovt,
}

impl UnsupportedTable {
    fn from_sig(sig: [u8; 4]) -> Option<Self> {
        match sig {
            IVRS_SIG => Some(Self::Ivrs),
            VIOT_SIG => Some(Self::Viot),
            RIMT_SIG => Some(Self::Rimt),
            IOVT_SIG => Some(Self::Iovt),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ivrs => "IVRS",
            Self::Viot => "VIOT",
            Self::Rimt => "RIMT",
            Self::Iovt => "IOVT",
        }
    }

    fn unsupported_message(self) -> &'static str {
        match self {
            Self::Ivrs => "ACPI IVRS table is present, but AMD-Vi routing is not supported",
            Self::Viot => {
                "ACPI VIOT table is present, but VirtIO IOMMU ACPI routing is not supported"
            }
            Self::Rimt => {
                "ACPI RIMT table is present, but RISC-V IOMMU ACPI routing is not supported"
            }
            Self::Iovt => {
                "ACPI IOVT table is present, but LoongArch IOMMU ACPI routing is not supported"
            }
        }
    }
}

/// Validation failure reported while parsing ACPI DMA remapping tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DmaRemapError {
    table: &'static str,
    kind: &'static str,
    detail: &'static str,
}

impl DmaRemapError {
    pub(super) const fn new(table: &'static str, kind: &'static str, detail: &'static str) -> Self {
        Self {
            table,
            kind,
            detail,
        }
    }
}

impl fmt::Display for DmaRemapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ACPI {} [{}]: {}", self.table, self.kind, self.detail)
    }
}

enum AcpiDmaRoute {
    NotTranslated,
    Dmar(DmarMatch),
    Iort(IortMatch),
}

impl System {
    /// OEM and table IDs when the validated root and FADT agree. A BSP
    /// can use these facts without mapping firmware pointers a second time.
    pub fn dma_platform_oem(&self) -> Option<([u8; 6], [u8; 8])> {
        self.dma_remap.as_ref().ok()?.platform_oem
    }

    /// Combines `_CCA` with the IORT PCI root memory properties, including
    /// for endpoints whose mappings lead only to an interrupt translator.
    /// The second result is the inclusive address limit, if declared.
    pub fn pci_root_dma(
        &self,
        segment: u16,
        cca: Option<bool>,
    ) -> Result<(Option<bool>, Option<u64>), OnProbeError> {
        let tables = self
            .dma_remap
            .as_ref()
            .map_err(|err| OnProbeError::other(format!("ACPI DMA remapping: {err}")))?;
        let Some((coherent, bits)) = tables.iort.as_ref().and_then(|t| t.pci_root(segment)) else {
            return Ok((cca, None));
        };
        if cca.is_some_and(|value| value != coherent) {
            return Err(OnProbeError::other(format!(
                "PCI segment {segment}: _CCA conflicts with IORT coherency"
            )));
        }
        let limit = match bits {
            Some(width @ 1..=64) => Some(u64::MAX >> (64 - width)),
            Some(_) => {
                return Err(OnProbeError::other(format!(
                    "PCI segment {segment}: invalid IORT DMA address width"
                )));
            }
            None => None,
        };
        Ok((Some(coherent), limit))
    }

    /// Checks whether a PCI endpoint requires ACPI DMA remapping.
    ///
    /// Returns `Ok(())` only when all present remapping tables are valid and
    /// none covers `address` along `bridges` (root bus down to parent bridge).
    pub fn check_pci_dma_route(
        &self,
        address: PciAddress,
        bridges: &[PciAddress],
    ) -> Result<(), OnProbeError> {
        let route = self.resolve_pci_dma_route(address, bridges)?;
        require_untranslated(&format_args!("PCI {address}"), &route)
    }

    /// Checks whether an ACPI namespace device requires ACPI DMA remapping.
    ///
    /// Returns `Ok(())` only when all present remapping tables are valid and
    /// none covers `path`.
    pub fn check_device_dma_route(&self, path: &str) -> Result<(), OnProbeError> {
        let route = self.resolve_device_dma_route(path)?;
        require_untranslated(&format_args!("ACPI device {path}"), &route)
    }

    /// Finds the single generic controller that can be claimed exclusively
    /// for PCI. This authorizes discovery, not bypass or stream attachment.
    pub fn pci_smmuv3_controller(&self) -> Result<Option<u64>, OnProbeError> {
        let remap = self
            .dma_remap
            .as_ref()
            .map_err(|err| OnProbeError::other(format!("ACPI DMA remapping: {err}")))?;
        let Some(iort) = &remap.iort else {
            return Ok(None);
        };
        if remap.dmar.is_some() || !remap.unsupported.is_empty() {
            return Err(OnProbeError::Unsupported(
                "cannot claim an IORT controller alongside other remappers",
            ));
        }
        iort.pci_controller()
    }

    /// Resolves a PCI endpoint's ACPI IORT route to a generic Arm SMMUv3
    /// suitable for the existing stage-1 backend.
    ///
    /// Returns `Ok(None)` only when no translation is required. Returns `Err`
    /// for corrupt/conflicting tables, unsupported translation tables/models,
    /// or ambiguous root-complex address limits.
    pub fn pci_smmuv3_route(
        &self,
        address: PciAddress,
        bridges: &[PciAddress],
    ) -> Result<Option<AcpiSmmuV3Route>, OnProbeError> {
        match self.resolve_pci_dma_route(address, bridges)? {
            AcpiDmaRoute::NotTranslated => Ok(None),
            AcpiDmaRoute::Dmar(_) => Err(OnProbeError::Unsupported(
                "ACPI DMAR translation is not supported by the Arm SMMUv3 backend",
            )),
            AcpiDmaRoute::Iort(matched) => to_smmuv3_route(address, matched),
        }
    }

    fn resolve_pci_dma_route(
        &self,
        address: PciAddress,
        bridges: &[PciAddress],
    ) -> Result<AcpiDmaRoute, OnProbeError> {
        let remap = self
            .dma_remap
            .as_ref()
            .map_err(|err| OnProbeError::other(format!("PCI {address}: {err}")))?;
        let chain = validate_pci_chain(address, bridges)?;
        let rid = pci_requester_id(address);
        let root_buses = self.known_root_buses(address.segment());

        let dmar = match &remap.dmar {
            Some(table) => table
                .match_pci(address, &chain, &root_buses)
                .map_err(|err| OnProbeError::other(format!("PCI {address}: {err}")))?,
            None => None,
        };
        let iort = match &remap.iort {
            Some(table) => table
                .match_pci(address.segment(), rid)
                .map_err(|err| OnProbeError::other(format!("PCI {address}: {err}")))?,
            None => None,
        };
        select_route(
            &format_args!("PCI {address}"),
            dmar,
            iort,
            &remap.unsupported,
        )
    }

    fn resolve_device_dma_route(&self, path: &str) -> Result<AcpiDmaRoute, OnProbeError> {
        let remap = self
            .dma_remap
            .as_ref()
            .map_err(|err| OnProbeError::other(format!("ACPI device {path}: {err}")))?;
        let normalized = normalize_acpi_path(path).map_err(|reason| {
            OnProbeError::other(format!("invalid ACPI device path '{path}': {reason}"))
        })?;

        let dmar = match &remap.dmar {
            Some(table) => table
                .match_device(&normalized)
                .map_err(|err| OnProbeError::other(format!("ACPI device {path}: {err}")))?,
            None => None,
        };
        let iort = match &remap.iort {
            Some(table) => table
                .match_device(&normalized)
                .map_err(|err| OnProbeError::other(format!("ACPI device {path}: {err}")))?,
            None => None,
        };
        select_route(
            &format_args!("ACPI device {path}"),
            dmar,
            iort,
            &remap.unsupported,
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

/// Parses and validates all present ACPI DMA remapping tables in place.
pub(super) fn parse_tables(
    tables: &AcpiTables<AcpiHandler>,
    handler: &AcpiHandler,
) -> Result<AcpiDmaRemap, DmaRemapError> {
    let mut remap = AcpiDmaRemap::default();
    let root_oem = validate_root(handler)?;
    let mut fadt_seen = false;
    for phys_address in tables.table_entries() {
        let Some(signature) = read_signature(phys_address, handler)? else {
            continue;
        };
        match signature {
            [b'F', b'A', b'C', b'P'] => {
                if fadt_seen {
                    return Err(DmaRemapError::new(
                        "FADT",
                        "duplicate",
                        "multiple fixed tables",
                    ));
                }
                fadt_seen = true;
                let oem = with_validated_sdt("FADT", phys_address, handler, |bytes| {
                    Ok(table_oem(bytes))
                })?;
                remap.platform_oem = (root_oem == oem).then_some(oem);
            }
            DMAR_SIG => {
                if remap.dmar.is_some() {
                    return Err(DmaRemapError::new(
                        "DMAR",
                        "duplicate",
                        "duplicate DMAR table is not allowed",
                    ));
                }
                remap.dmar = Some(with_validated_sdt(
                    "DMAR",
                    phys_address,
                    handler,
                    dmar::parse_dmar,
                )?);
            }
            IORT_SIG => {
                if remap.iort.is_some() {
                    return Err(DmaRemapError::new(
                        "IORT",
                        "duplicate",
                        "duplicate IORT table is not allowed",
                    ));
                }
                remap.iort = Some(with_validated_sdt(
                    "IORT",
                    phys_address,
                    handler,
                    iort::parse_iort,
                )?);
            }
            sig => {
                if let Some(table) = UnsupportedTable::from_sig(sig) {
                    with_validated_sdt(table.name(), phys_address, handler, |_| Ok(()))?;
                    remap.unsupported.push(table);
                }
            }
        }
    }
    Ok(remap)
}

fn validate_root(handler: &AcpiHandler) -> Result<([u8; 6], [u8; 8]), DmaRemapError> {
    // SAFETY: System retains the same permanent RSDP mapping used to
    // construct AcpiTables. The ACPI library checks a fixed 20 or 36 bytes.
    let rsdp =
        unsafe { PhysicalMapping::<_, Rsdp>::new(handler.root.rsdp, size_of::<Rsdp>(), handler) };
    rsdp.validate()
        .map_err(|_| DmaRemapError::new("RSDP", "header", "invalid root pointer"))?;
    let (address, signature, stride) = if rsdp.revision() > 1 && rsdp.xsdt_address() != 0 {
        let address = usize::try_from(rsdp.xsdt_address())
            .map_err(|_| DmaRemapError::new("XSDT", "header", "root address too large"))?;
        (address, b"XSDT", 8)
    } else {
        (rsdp.rsdt_address() as usize, b"RSDT", 4)
    };
    with_validated_sdt("RSDT/XSDT", address, handler, |bytes| {
        if !bytes.starts_with(signature)
            || !(bytes.len() - size_of::<SdtHeader>()).is_multiple_of(stride)
        {
            return Err(DmaRemapError::new(
                "RSDT/XSDT",
                "header",
                "invalid table directory",
            ));
        }
        Ok(table_oem(bytes))
    })
}

fn table_oem(bytes: &[u8]) -> ([u8; 6], [u8; 8]) {
    // with_validated_sdt has established the full fixed header.
    let mut oem = [0; 6];
    let mut table = [0; 8];
    oem.copy_from_slice(&bytes[10..16]);
    table.copy_from_slice(&bytes[16..24]);
    (oem, table)
}

fn to_smmuv3_route(
    address: PciAddress,
    matched: IortMatch,
) -> Result<Option<AcpiSmmuV3Route>, OnProbeError> {
    if matched.smmu_kind != IortSmmuKind::SmmuV3 {
        return Err(OnProbeError::Unsupported(
            "ACPI IORT SMMUv1/v2 requires translation, but only generic SMMUv3 is supported",
        ));
    }
    if matched.model != SMMU_V3_GENERIC_MODEL {
        warn!(
            "PCI {address}: unsupported IORT SMMUv3 model {}",
            matched.model
        );
        return Err(OnProbeError::Unsupported(
            "ACPI IORT SMMUv3 model is not supported by the generic stage-1 backend",
        ));
    }
    let Some(address_bits) = matched.address_bits else {
        return Err(OnProbeError::other(format!(
            "PCI {address}: IORT PCI Root Complex lacks MemoryAddressLimit"
        )));
    };
    if address_bits == 0 || address_bits > 64 {
        return Err(OnProbeError::other(format!(
            "PCI {address}: invalid IORT MemoryAddressLimit {address_bits}"
        )));
    }
    if matched.base_address == 0
        || matched.base_address & 0xfff != 0
        || matched
            .base_address
            .checked_add(SMMU_V3_MMIO_SIZE)
            .is_none()
    {
        return Err(OnProbeError::other(format!(
            "PCI {address}: invalid IORT SMMUv3 register window"
        )));
    }
    Ok(Some(AcpiSmmuV3Route {
        base_address: matched.base_address,
        stream_id: matched.output_id,
        coherent_walk: matched.coherent_walk,
        coherent_dma: matched.coherent_dma,
        address_bits,
    }))
}

fn require_untranslated(
    requester: &fmt::Arguments<'_>,
    route: &AcpiDmaRoute,
) -> Result<(), OnProbeError> {
    match route {
        AcpiDmaRoute::NotTranslated => Ok(()),
        AcpiDmaRoute::Dmar(matched) => {
            warn!(
                "{requester}: matched ACPI DMAR DRHD (segment={}, scope={:?})",
                matched.segment, matched.scope
            );
            Err(OnProbeError::Unsupported(
                "ACPI DMAR requires DMA translation, but no Intel VT-d driver is available",
            ))
        }
        AcpiDmaRoute::Iort(matched) => {
            warn!(
                "{requester}: matched ACPI IORT {:?} (model={}, coherent_walk={}, coherent_dma={})",
                matched.smmu_kind, matched.model, matched.coherent_walk, matched.coherent_dma
            );
            match matched.smmu_kind {
                IortSmmuKind::SmmuV3 => Err(OnProbeError::Unsupported(
                    "ACPI IORT SMMUv3 requires a bound domain, not direct DMA",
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
    dmar: Option<DmarMatch>,
    iort: Option<IortMatch>,
    unsupported: &[UnsupportedTable],
) -> Result<AcpiDmaRoute, OnProbeError> {
    if dmar.is_some() && iort.is_some() {
        return Err(OnProbeError::other(format!(
            "{requester}: matches both DMAR and IORT translation routes"
        )));
    }
    if let Some(matched) = dmar {
        return Ok(AcpiDmaRoute::Dmar(matched));
    }
    if let Some(matched) = iort {
        return Ok(AcpiDmaRoute::Iort(matched));
    }
    if let Some(&table) = unsupported.first() {
        warn!(
            "{requester}: blocked by present ACPI {} table",
            table.name()
        );
        return Err(OnProbeError::Unsupported(table.unsupported_message()));
    }
    Ok(AcpiDmaRoute::NotTranslated)
}

fn read_signature(
    phys_address: usize,
    handler: &AcpiHandler,
) -> Result<Option<[u8; 4]>, DmaRemapError> {
    if phys_address == 0 {
        return Ok(None);
    }
    if phys_address.checked_add(size_of::<SdtHeader>()).is_none() {
        return Err(DmaRemapError::new(
            "SDT",
            "header",
            "table header address range overflows",
        ));
    }
    // SAFETY: `phys_address` is non-null from RSDT/XSDT, the header span does
    // not overflow, and `handler` returns a permanent immutable mapping.
    let map = unsafe { PhysicalMapping::<_, [u8; 4]>::new(phys_address, 4, handler) };
    Ok(Some(*map))
}

fn with_validated_sdt<T>(
    table: &'static str,
    phys_address: usize,
    handler: &AcpiHandler,
    parse: impl FnOnce(&[u8]) -> Result<T, DmaRemapError>,
) -> Result<T, DmaRemapError> {
    let header_len = size_of::<SdtHeader>();
    if phys_address == 0 || phys_address.checked_add(header_len).is_none() {
        return Err(DmaRemapError::new(
            table,
            "header",
            "invalid SDT header address range",
        ));
    }
    // SAFETY: `phys_address` is non-null, covers `SdtHeader` without overflow,
    // and is backed by immutable firmware memory through `handler`.
    let header_map =
        unsafe { PhysicalMapping::<_, SdtHeader>::new(phys_address, header_len, handler) };
    let length = header_map.length as usize;
    drop(header_map);
    if !(header_len..=16 * 1024 * 1024).contains(&length)
        || phys_address.checked_add(length).is_none()
    {
        return Err(DmaRemapError::new(table, "header", "invalid SDT length"));
    }
    // SAFETY: `length` is validated to include the header, fit a Rust slice,
    // and stay within address bounds for the lifetime of `mapping`.
    let mapping = unsafe { PhysicalMapping::<_, u8>::new(phys_address, length, handler) };
    // SAFETY: `mapping` covers `length` initialized bytes with byte alignment.
    let bytes = unsafe { core::slice::from_raw_parts(mapping.as_ptr(), length) };
    if bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) != 0 {
        return Err(DmaRemapError::new(
            table,
            "checksum",
            "invalid ACPI checksum",
        ));
    }
    parse(bytes)
}

fn validate_pci_chain(
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<Vec<PciAddress>, OnProbeError> {
    validate_pci_bdf(address, "endpoint")?;
    let mut chain = Vec::with_capacity(bridges.len() + 1);
    let mut seen_buses = Vec::with_capacity(bridges.len() + 1);
    for &bridge in bridges {
        validate_pci_bdf(bridge, "bridge")?;
        if bridge.segment() != address.segment() {
            return Err(OnProbeError::other(format!(
                "PCI {address}: bridge segment does not match endpoint segment"
            )));
        }
        if seen_buses.contains(&bridge.bus()) {
            return Err(OnProbeError::other(format!(
                "PCI {address}: bridge path repeats bus {}",
                bridge.bus()
            )));
        }
        seen_buses.push(bridge.bus());
        chain.push(bridge);
    }
    if seen_buses.contains(&address.bus()) {
        return Err(OnProbeError::other(format!(
            "PCI {address}: bridge path repeats endpoint bus {}",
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
        let lead_ok = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
        let tail_ok = bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_');
        if !lead_ok || !tail_ok {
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

pub(super) fn read_u8(table: &'static str, bytes: &[u8], off: usize) -> Result<u8, DmaRemapError> {
    bytes
        .get(off)
        .copied()
        .ok_or_else(|| DmaRemapError::new(table, "truncated", "unexpected end of table"))
}

pub(super) fn read_u16(
    table: &'static str,
    bytes: &[u8],
    off: usize,
) -> Result<u16, DmaRemapError> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| DmaRemapError::new(table, "bounds", "offset overflow"))?;
    let s = bytes
        .get(off..end)
        .ok_or_else(|| DmaRemapError::new(table, "truncated", "unexpected end of table"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

pub(super) fn read_u32(
    table: &'static str,
    bytes: &[u8],
    off: usize,
) -> Result<u32, DmaRemapError> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| DmaRemapError::new(table, "bounds", "offset overflow"))?;
    let s = bytes
        .get(off..end)
        .ok_or_else(|| DmaRemapError::new(table, "truncated", "unexpected end of table"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub(super) fn read_u64(
    table: &'static str,
    bytes: &[u8],
    off: usize,
) -> Result<u64, DmaRemapError> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| DmaRemapError::new(table, "bounds", "offset overflow"))?;
    let s = bytes
        .get(off..end)
        .ok_or_else(|| DmaRemapError::new(table, "truncated", "unexpected end of table"))?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

pub(super) fn read_cstr_ascii<'a>(
    table: &'static str,
    bytes: &'a [u8],
    start: usize,
    limit: usize,
) -> Result<(&'a str, usize), DmaRemapError> {
    let region = bytes
        .get(start..limit)
        .ok_or_else(|| DmaRemapError::new(table, "bounds", "string out of bounds"))?;
    let Some(nul) = region.iter().position(|&b| b == 0) else {
        return Err(DmaRemapError::new(
            table,
            "string",
            "missing NUL terminator in ACPI name",
        ));
    };
    let text = &region[..nul];
    if text.is_empty() || !text.is_ascii() {
        return Err(DmaRemapError::new(
            table,
            "string",
            "ACPI name must be non-empty ASCII",
        ));
    }
    let s = core::str::from_utf8(text)
        .map_err(|_| DmaRemapError::new(table, "string", "invalid UTF-8 in ACPI name"))?;
    Ok((s, start + nul + 1))
}
