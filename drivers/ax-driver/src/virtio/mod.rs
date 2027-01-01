//! Bus discovery and per-requester DMA binding for VirtIO frontends.

use alloc::format;

pub use ax_virtio_transport::{Device, DeviceType};
use ax_virtio_transport::{Error, mmio};
use rdrive::probe::OnProbeError;

#[cfg(feature = "virtio-blk")]
pub mod block;
#[cfg(feature = "virtio-gpu-base")]
pub mod display;
#[cfg(feature = "virtio-input")]
/// Virtio input device discovery and registration.
pub mod input;
#[cfg(feature = "virtio-net")]
/// Virtio network device discovery and registration.
pub mod net;
#[cfg(feature = "virtio-socket")]
pub mod vsock;

/// Stable name used for VirtIO MMIO registrations and diagnostics.
pub const MMIO_DEVICE_NAME: &str = "virtio-mmio";

#[cfg(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
))]
crate::model_register!(
    name: "VirtIO MMIO",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["virtio,mmio"],
        on_probe: probe_fdt
    }],
);

#[cfg(any(
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
))]
fn probe_fdt(probe: rdrive::register::ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, platform_device) = probe.into_parts();
    // SAFETY: The probe exclusively owns this node. Only the matched
    // frontend below can take the mapping and publish device queues.
    let (device_type, transport) = unsafe { probe_fdt_mmio_device(&info)? };
    #[cfg(feature = "virtio-blk")]
    if device_type == DeviceType::Block {
        // SAFETY: This registration owns the current FDT probe. The live block
        // transport above came from this exact node and is moved to the sole
        // driver that can publish queues for the successful registration.
        return unsafe { block::register_fdt_transport(&info, platform_device, transport) };
    }
    #[cfg(feature = "virtio-net")]
    if device_type == DeviceType::Network {
        return net::register_fdt_transport(&info, platform_device, transport);
    }
    #[cfg(feature = "virtio-socket")]
    if device_type == DeviceType::Socket {
        return vsock::register_fdt_transport(&info, platform_device, transport);
    }
    #[cfg(feature = "virtio-gpu-base")]
    if device_type == DeviceType::GPU {
        let dma = require_direct_coherent_fdt_dma(&info, "virtio-gpu")?;
        let binding = crate::binding_info_from_fdt(&info)?;
        return display::register_transport_with_info(platform_device, transport, binding, dma);
    }
    #[cfg(feature = "virtio-input")]
    if device_type == DeviceType::Input {
        let dma = require_direct_coherent_fdt_dma(&info, "virtio-input")?;
        let binding = crate::binding_info_from_fdt(&info)?;
        return input::register_transport_with_info(platform_device, transport, binding, dma);
    }
    Err(OnProbeError::NotMatch)
}

/// Maps the first VirtIO MMIO window of an exclusively claimed FDT node.
///
/// # Safety
/// The caller must own this probe and must not register any other driver
/// against the window while its device, interrupt or queue endpoints exist.
pub unsafe fn probe_fdt_mmio_device(
    info: &rdrive::register::FdtInfo<'_>,
) -> Result<(DeviceType, Device), OnProbeError> {
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let base = usize::try_from(reg.address)
        .map_err(|_| OnProbeError::other("VirtIO MMIO address does not fit usize"))?;
    let size = usize::try_from(reg.size.unwrap_or(0x1000))
        .map_err(|_| OnProbeError::other("VirtIO MMIO size does not fit usize"))?;
    // SAFETY: The FDT window belongs to this probe for the lifetime of
    // the returned control, interrupt and queue endpoints.
    let device = unsafe { map_device(base, size)? };
    Ok((device.device_type(), device))
}

/// Registers a static MMIO device that does not require firmware IRQ metadata.
///
/// # Safety
/// The window must belong exclusively to this function and remain reserved
/// while the frontend is live. `dma` must be the capability of this requester.
#[cfg(any(feature = "virtio-gpu-base", feature = "virtio-input"))]
pub unsafe fn register_static_mmio(
    platform_device: rdrive::PlatformDevice,
    base: usize,
    size: usize,
    dma: dma_api::DeviceDma,
) -> Result<(), OnProbeError> {
    // SAFETY: The caller reserves the entire MMIO window for this function.
    let device = unsafe { map_device(base, size)? };
    require_direct_coherent_untranslated(&dma, MMIO_DEVICE_NAME)?;
    match device.device_type() {
        #[cfg(feature = "virtio-gpu-base")]
        DeviceType::GPU => display::register_transport(platform_device, device, dma),
        #[cfg(feature = "virtio-input")]
        DeviceType::Input => input::register_transport(platform_device, device, dma),
        DeviceType::Block | DeviceType::Network | DeviceType::Socket => Err(OnProbeError::other(
            "VirtIO device requires a resolved IRQ binding",
        )),
        _ => Err(OnProbeError::NotMatch),
    }
}

unsafe fn map_device(base: usize, size: usize) -> Result<Device, OnProbeError> {
    if size == 0 || base.checked_add(size - 1).is_none() {
        return Err(OnProbeError::other("invalid VirtIO MMIO range"));
    }
    let mapping = mmio_api::ioremap(base.into(), size).map_err(|err| {
        OnProbeError::other(format!("cannot map VirtIO MMIO {base:#x}+{size:#x}: {err}"))
    })?;
    // SAFETY: The caller reserves the physical range. The mapping is owned
    // by the returned endpoints, and probe checks the layout before use.
    unsafe { mmio::probe(mapping) }.map_err(|err| match err {
        Error::InvalidDevice => OnProbeError::NotMatch,
        _ => OnProbeError::other(format!("VirtIO MMIO probe at {base:#x}: {err}")),
    })
}

/// Verifies that a PCI endpoint can use direct, coherent, untranslated
/// guest-physical DMA through `crate::pci::device_dma`.
#[cfg(all(
    feature = "pci",
    any(
        feature = "virtio-input",
        feature = "virtio-socket",
        feature = "virtio-gpu-base",
        feature = "virtio-snd",
    )
))]
pub(crate) fn require_direct_coherent_pci_dma(
    probe: &rdrive::probe::pci::ProbePci<'_>,
    name: &str,
) -> Result<dma_api::DeviceDma, OnProbeError> {
    let info = probe.info();
    if info.iommu.is_some() {
        return Err(OnProbeError::other(format!(
            "{name} requires guest-physical DMA without an IOMMU"
        )));
    }
    if !info.dma_coherent {
        return Err(OnProbeError::other(format!(
            "{name} requires coherent PCI DMA"
        )));
    }
    let dma = crate::pci::device_dma(probe, u64::MAX)?;
    require_direct_coherent_untranslated(&dma, name)?;
    Ok(dma)
}

/// Verifies an FDT VirtIO path through the shared `fdt_device_dma` resolver.
#[cfg(any(
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket"
))]
pub(super) fn require_direct_coherent_fdt_dma(
    info: &rdrive::register::FdtInfo<'_>,
    name: &str,
) -> Result<dma_api::DeviceDma, OnProbeError> {
    let dma =
        crate::binding_resolver::fdt_device_dma(info, dma_api::DmaConstraints::new(u64::MAX))?;
    require_direct_coherent_untranslated(&dma, name)?;
    Ok(dma)
}

#[cfg(any(
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
    feature = "virtio-snd",
))]
fn require_direct_coherent_untranslated(
    dma: &dma_api::DeviceDma,
    name: &str,
) -> Result<(), OnProbeError> {
    if dma.info().domain() != dma_api::DmaDomainId::Direct {
        return Err(OnProbeError::other(format!(
            "{name} requires direct guest-physical DMA"
        )));
    }
    if dma.info().coherency() != dma_api::DmaCoherency::Coherent {
        return Err(OnProbeError::other(format!("{name} requires coherent DMA")));
    }
    // These frontends do not negotiate ACCESS_PLATFORM. A translated bus
    // address must never be published as a guest physical address.
    let ram = crate::platform_dma::guest_ram_windows(name)?;
    for window in ram.windows() {
        if !dma
            .translate_direct_range(window.phys_start(), window.len())
            .is_ok_and(|addr| addr.as_u64() == window.phys_start().as_u64())
        {
            return Err(OnProbeError::other(format!(
                "{name} requires coherent identity DMA covering guest RAM"
            )));
        }
    }
    Ok(())
}

/// Binds a coherent VirtIO device after it has declined ACCESS_PLATFORM.
/// Callers must reject conflicting firmware routes and noncoherent devices.
#[cfg(feature = "virtio-net")]
fn bind_guest_dma(name: &str) -> Result<dma_api::DeviceDma, OnProbeError> {
    let windows = crate::platform_dma::guest_ram_windows(name)?;
    let constraints = crate::binding_resolver::window_constraint_ceiling(&windows);
    // SAFETY: without ACCESS_PLATFORM, VirtIO 1.2 section 6.1 guarantees
    // untranslated access to guest physical RAM. Only bind that RAM.
    unsafe { axklib::dma::bind_direct(windows, dma_api::DmaCoherency::Coherent, constraints) }
        .map_err(|error| OnProbeError::other(format!("{name} DMA: {error}")))
}
