use ax_lazyinit::OnceLock;
use loongarch_intc_driver::{EioVector, PchInput, PchPicConfig, PchPicCpuInterface, PchPicParts};
use rdif_intc::AcpiGsiController;
use rdrive::{
    PlatformDevice, module_driver,
    probe::{OnProbeError, acpi::AcpiPchPic},
    register::{ProbeAcpi, ProbeFdt},
};

use crate::{
    common::ioremap,
    irq_routing::{
        CascadeTransitionError, PchPicFirmwareCount, PchPicInputCountSource,
        apply_parent_first_transition, pch_pic_input_count_source,
    },
    setup::MmioRaw,
};

const DEFAULT_PCH_PIC_SIZE: usize = 0x400;

struct PchRuntime {
    domain: crate::irq::IrqDomainId,
    cpu_interface: PchPicCpuInterface,
}

static RUNTIME: OnceLock<PchRuntime> = OnceLock::new();

module_driver!(
    name: "Loongson PCH-PIC",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &[
                "loongson,ls7a-pch-pic",
                "loongson,pch-pic-1.0",
                "loongson,pch-pic",
            ],
            on_probe: probe_pch_pic_fdt
        },
        ProbeKind::Acpi {
            ids: &[],
            on_probe: probe_pch_pic_acpi
        },
    ],
);

pub fn irq_for_external_vector(vector: EioVector) -> Option<rdif_intc::IrqId> {
    let runtime = runtime()?;
    let input = runtime.cpu_interface.input_for_external_vector(vector)?;
    Some(rdif_intc::IrqId::new(
        runtime.domain,
        rdif_intc::HwIrq(input.raw() as u32),
    ))
}

/// Applies a PCH-PIC local enable transition with its parent EIO vector.
///
/// The PCH lock used to derive the immutable vector is released before the
/// EIO controller is changed. The local PCH lock is acquired only afterwards,
/// so the transaction never nests two `rdrive` controller locks. If the local
/// step fails, the parent is restored to its previous state.
pub fn set_irq_enabled(irq: crate::irq::IrqId, enabled: bool) -> Result<(), rdif_intc::IrqError> {
    let vector = external_vector_for_irq(irq)?;
    match apply_parent_first_transition(
        enabled,
        |state| super::eiointc::set_vector_enabled(vector, state),
        |state| crate::irq::set_controller_irq_enabled(irq, state),
    ) {
        Ok(()) => Ok(()),
        Err(CascadeTransitionError::Parent(error) | CascadeTransitionError::Local(error)) => {
            Err(error)
        }
        Err(CascadeTransitionError::Rollback { local, rollback }) => {
            warn!(
                "failed to roll back EIOINTC vector {vector:?} after PCH-PIC error {local:?}: \
                 {rollback:?}"
            );
            Err(rdif_intc::IrqError::Controller)
        }
    }
}

pub fn resolve_acpi_route(
    route: &rdif_intc::AcpiGsiRoute,
) -> Result<rdif_intc::IrqId, rdif_intc::IrqError> {
    if route.controller != AcpiGsiController::PchPic {
        return Err(rdif_intc::IrqError::Unsupported);
    }
    if !rdrive::is_initialized() {
        return Err(rdif_intc::IrqError::Controller);
    }

    // Find the controller instance that owns this route before programming
    // hardware. More than one match is an ambiguity, not a reason to pick the
    // first registered domain.
    let mut selected = None;
    for domain in crate::irq::domains_by_kind(crate::irq::IrqDomainKind::LoongArchPchPic) {
        let intc = crate::irq::intc_by_domain(domain.id)?;
        let intc = intc.try_lock().map_err(|_| rdif_intc::IrqError::Busy)?;
        if intc.supports_acpi_gsi(route) && selected.replace(domain.id).is_some() {
            return Err(rdif_intc::IrqError::Controller);
        }
    }
    let Some(domain) = selected else {
        return Err(rdif_intc::IrqError::Unsupported);
    };

    let intc = crate::irq::intc_by_domain(domain)?;
    let mut intc = intc.try_lock().map_err(|_| rdif_intc::IrqError::Busy)?;
    let translation = intc.translate_acpi(route)?;
    intc.configure_acpi(&translation, route)?;
    Ok(translation.id)
}

fn runtime() -> Option<&'static PchRuntime> {
    RUNTIME.get()
}

fn external_vector_for_irq(irq: crate::irq::IrqId) -> Result<EioVector, rdif_intc::IrqError> {
    let intc = crate::irq::intc_by_domain(irq.domain)?;
    let intc = intc.try_lock().map_err(|_| rdif_intc::IrqError::Busy)?;
    let intc = intc
        .downcast::<loongarch_intc_driver::PchPicController>()
        .map_err(|_| rdif_intc::IrqError::InvalidIrq)?;
    let input = PchInput::new(irq.hwirq.0 as usize).map_err(|_| rdif_intc::IrqError::InvalidIrq)?;
    intc.external_vector_for_input(input)
        .map_err(|_| rdif_intc::IrqError::InvalidIrq)
}

fn probe_pch_pic_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let base_vector = info
        .node
        .as_node()
        .get_property("loongson,pic-base-vec")
        .and_then(|property| property.get_u32())
        .unwrap_or(0) as usize;
    let vector_count = info
        .node
        .as_node()
        .get_property("loongson,pic-num-vecs")
        .and_then(|property| property.get_u32())
        .map(|count| count as usize);
    let mmio = ioremap(
        reg.address,
        reg.size.unwrap_or(DEFAULT_PCH_PIC_SIZE as u64) as usize,
    )
    .map_err(|error| OnProbeError::other(format!("failed to map PCH-PIC: {error:?}")))?;
    let input_count = vector_count.map_or(PchPicInputCountSource::HardwareId, |count| {
        pch_pic_input_count_source(PchPicFirmwareCount::ExplicitInputCount(count))
    });
    let config = pch_pic_config(&mmio, base_vector, 0, input_count)
        .map_err(|error| OnProbeError::other(format!("invalid PCH-PIC config: {error}")))?;

    register_pch_pic(dev, mmio, config, None)
}

fn probe_pch_pic_acpi(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let pch_pics = info.root.routing().pch_pics();
    let [pch_pic] = pch_pics else {
        return if pch_pics.is_empty() {
            Err(OnProbeError::NotMatch)
        } else {
            // A second PCH-PIC would reuse the same ACPI PlatformDevice id, so
            // its Intc capability would either panic in rdrive or be shadowed
            // by the first controller. Keep the unsupported topology explicit
            // until controllers have a distinct capability identity.
            Err(OnProbeError::other(
                "multiple PCH-PIC instances are not supported",
            ))
        };
    };
    register_acpi_pch_pic(dev, *pch_pic)
}

fn register_acpi_pch_pic(dev: PlatformDevice, info: AcpiPchPic) -> Result<(), OnProbeError> {
    let size = if info.mmio_size == 0 {
        DEFAULT_PCH_PIC_SIZE
    } else {
        usize::from(info.mmio_size)
    };
    let mmio = ioremap(info.address, size)
        .map_err(|error| OnProbeError::other(format!("failed to map ACPI PCH-PIC: {error:?}")))?;
    let input_count = pch_pic_input_count_source(PchPicFirmwareCount::AcpiGsiRoutingSpan(
        usize::from(info.gsi_count),
    ));
    let config = pch_pic_config(&mmio, 0, info.id, input_count)
        .map_err(|error| OnProbeError::other(format!("invalid ACPI PCH-PIC config: {error}")))?;
    register_pch_pic(
        dev,
        mmio,
        config,
        Some(crate::irq::IrqDomainInstanceKey::FirmwareId(u32::from(
            info.id,
        ))),
    )
}

fn pch_pic_config(
    mmio: &MmioRaw,
    base_vector: usize,
    controller_id: u16,
    input_count: PchPicInputCountSource,
) -> Result<PchPicConfig, loongarch_intc_driver::IntcError> {
    match input_count {
        PchPicInputCountSource::HardwareId => {
            PchPicConfig::detect(mmio, base_vector, controller_id)
        }
        PchPicInputCountSource::Explicit(count) => {
            PchPicConfig::new(base_vector, count, controller_id)
        }
    }
}

fn register_pch_pic(
    dev: PlatformDevice,
    mmio: MmioRaw,
    config: PchPicConfig,
    instance: Option<crate::irq::IrqDomainInstanceKey>,
) -> Result<(), OnProbeError> {
    if !crate::irq::domains_by_kind(crate::irq::IrqDomainKind::LoongArchPchPic).is_empty() {
        return Err(OnProbeError::other(
            "multiple PCH-PIC instances are not supported",
        ));
    }
    let PchPicParts {
        controller,
        cpu_interface,
    } = PchPicParts::new(mmio, config)
        .map_err(|error| OnProbeError::other(format!("failed to initialize PCH-PIC: {error}")))?;
    let domain = crate::irq::register_root(
        dev.descriptor.device_id(),
        crate::irq::IrqDomainKind::LoongArchPchPic,
        instance,
    )
    .map_err(|error| {
        OnProbeError::other(format!("failed to register PCH-PIC domain: {error:?}"))
    })?;

    dev.register(rdif_intc::Intc::new(domain, controller));
    // The public domain registry owns the controller instance identity above.
    // This private runtime only keeps the single PCH cascade CPU interface;
    // the registry guard makes a second controller an explicit probe error.
    let _ = RUNTIME.call_once(|| PchRuntime {
        domain,
        cpu_interface,
    });
    Ok(())
}
