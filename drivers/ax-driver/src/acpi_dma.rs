//! Translate ACPI facts for the actual DMA requester, not the ECAM aperture.

use alloc::{format, vec::Vec};
use core::num::NonZeroU64;

use dma_api::{
    DeviceDma, DirectWindow, DirectWindows, DmaAddr, DmaCoherency, DmaConstraints, DmaPhysAddr,
};
use rdrive::probe::{
    OnProbeError,
    acpi::{AcpiDmaConfig, AcpiDmaRange, AcpiInfo},
};

use crate::{
    binding_resolver::bind_direct_windows,
    platform_dma::{BusDmaDefaults, DmaBus, bus_defaults},
};

/// Bind a non-PCI ACPI master before constructing its queues. Registration
/// must retain this same capability rather than resolve the requester again.
pub fn acpi_device_dma(
    info: &AcpiInfo<'_>,
    constraints: DmaConstraints,
) -> Result<DeviceDma, OnProbeError> {
    info.root.check_device_dma_route(info.path)?;
    let config = info.dma_config()?;
    if !config.aml_loaded {
        return Err(OnProbeError::other(format!(
            "ACPI {}: AML unavailable for namespace DMA requester",
            info.path
        )));
    }
    let (windows, coherency) = resolve(config, || bus_defaults(DmaBus::Acpi(info.path)))
        .map_err(|reason| OnProbeError::other(format!("ACPI {}: {reason}", info.path)))?;
    bind_direct_windows(info.path, windows, coherency, constraints)
}

#[cfg(pci_dma)]
pub(crate) fn pci_windows(
    address: rdrive::probe::pci::PciAddress,
    bridges: &[rdrive::probe::pci::PciAddress],
) -> Result<(DirectWindows, DmaCoherency, Option<u64>), OnProbeError> {
    rdrive::probe::acpi::with_acpi(|system| {
        system.check_pci_dma_route(address, bridges)?;
        let mut config = system.pci_dma_config(address, bridges)?;
        let (coherent, limit) = system.pci_root_dma(address.segment(), config.coherent)?;
        config.coherent = coherent;
        let bus = DmaBus::PciAcpi(address, config.aml_loaded);
        resolve(config, || bus_defaults(bus))
            .map(|(windows, cache)| (windows, cache, limit))
            .map_err(|reason| OnProbeError::other(format!("ACPI PCI {address}: {reason}")))
    })
    .ok_or_else(|| OnProbeError::other(format!("PCI {address}: missing firmware root")))?
}

fn resolve(
    config: AcpiDmaConfig,
    defaults: impl FnOnce() -> Result<BusDmaDefaults, OnProbeError>,
) -> Result<(DirectWindows, DmaCoherency), OnProbeError> {
    let windows = config.ranges.map(declared_windows).transpose()?;
    let cache = config.coherent.map(|coherent| {
        if coherent {
            DmaCoherency::Coherent
        } else {
            DmaCoherency::NonCoherent
        }
    });
    let fallback = if windows.is_none() || cache.is_none() {
        defaults()?
    } else {
        BusDmaDefaults::default()
    };
    let windows = windows.or(fallback.windows).ok_or_else(|| {
        OnProbeError::other(if config.aml_loaded {
            "no _DMA or platform-confirmed direct bus"
        } else {
            "AML disabled and no platform-confirmed direct bus"
        })
    })?;
    let coherency = cache
        .or(fallback.coherency)
        .ok_or_else(|| OnProbeError::other("no _CCA or supported bus cache policy"))?;
    Ok((windows, coherency))
}

fn declared_windows(ranges: Vec<AcpiDmaRange>) -> Result<DirectWindows, OnProbeError> {
    let mut windows = Vec::new();
    windows
        .try_reserve_exact(ranges.len())
        .map_err(|_| OnProbeError::other("cannot allocate _DMA window records"))?;
    for range in ranges {
        let len = NonZeroU64::new(range.length)
            .ok_or_else(|| OnProbeError::other("empty _DMA window"))?;
        let window = DirectWindow::new(
            DmaPhysAddr::new(range.cpu_start),
            DmaAddr::from(range.dma_start),
            len,
        )
        .map_err(|_| OnProbeError::other("invalid _DMA address range"))?;
        windows.push(window);
    }
    DirectWindows::new(windows)
        .map_err(|_| OnProbeError::other("empty or overlapping _DMA windows"))
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn inherited_offsets_and_holes_survive_device_binding() {
        let config = AcpiDmaConfig {
            ranges: Some(vec![
                AcpiDmaRange {
                    cpu_start: 0x9000,
                    dma_start: 0x1000,
                    length: 0x1000,
                },
                AcpiDmaRange {
                    cpu_start: 0xc000,
                    dma_start: 0x2000,
                    length: 0x1000,
                },
            ]),
            coherent: Some(false),
            aml_loaded: true,
        };
        let (windows, policy) = resolve(config, || panic!("unexpected fallback")).unwrap();
        assert_eq!(policy, DmaCoherency::NonCoherent);
        let dma =
            bind_direct_windows("test", windows, policy, DmaConstraints::new(0x2fff)).unwrap();
        let translate = |pa, bytes| {
            dma.translate_direct_range(DmaPhysAddr::new(pa), NonZeroU64::new(bytes).unwrap())
        };
        assert_eq!(translate(0x9000, 0x1000).unwrap().as_u64(), 0x1000);
        assert_eq!(translate(0xcfff, 1).unwrap().as_u64(), 0x2fff);
        assert!(translate(0x9fff, 2).is_err());
    }

    #[test]
    fn malformed_declaration_cannot_use_a_default_and_disabled_aml_proves_nothing() {
        let config = AcpiDmaConfig {
            ranges: Some(vec![
                AcpiDmaRange {
                    cpu_start: 0x9000,
                    dma_start: 0x1000,
                    length: 0x1000,
                },
                AcpiDmaRange {
                    cpu_start: 0xb000,
                    dma_start: 0x1fff,
                    length: 0x1000,
                },
            ]),
            coherent: None,
            aml_loaded: true,
        };
        assert!(resolve(config, || panic!("malformed _DMA treated as absent")).is_err());
        let disabled = AcpiDmaConfig {
            ranges: None,
            coherent: None,
            aml_loaded: false,
        };
        assert!(resolve(disabled, || Ok(BusDmaDefaults::default())).is_err());
    }
}
