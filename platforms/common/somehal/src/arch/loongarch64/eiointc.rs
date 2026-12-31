use ax_lazyinit::OnceLock;
use loongarch_intc_driver::{
    EioIntcConfig, EioIntcCpuInterface, EioIntcParts, EioVector, NativeIocsr,
};
use rdrive::{
    PlatformDevice, module_driver,
    probe::OnProbeError,
    register::{ProbeAcpi, ProbeFdt},
};

const EIOINTC_CPU_IRQ: usize = 3;
const EIOINTC_VECTOR_COUNT: usize = 256;

type CpuInterface = EioIntcCpuInterface<NativeIocsr>;

struct EioRuntime {
    domain: crate::irq::IrqDomainId,
    cpu_interface: CpuInterface,
}

static RUNTIME: OnceLock<EioRuntime> = OnceLock::new();

module_driver!(
    name: "Loongson EIOINTC",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority(ProbePriority::INTC.0 - 1),
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &[
                "loongson,ls2k2000-eiointc",
                "loongson,ls3a5000-eiointc",
                "loongson,eiointc",
            ],
            on_probe: probe_eiointc_fdt
        },
        ProbeKind::Acpi {
            ids: &[],
            on_probe: probe_eiointc_acpi
        },
    ],
);

/// Sets a cascade gate and returns its actual prior state under one device lock.
pub(super) fn set_vector_enabled(
    vector: EioVector,
    enabled: bool,
) -> Result<bool, rdif_intc::IrqError> {
    let irq = irq_id(vector).ok_or(rdif_intc::IrqError::Controller)?;
    crate::irq::with_intc_by_domain(irq.domain, |intc| {
        let previous = intc.global_state(irq)?.enabled;
        if previous != enabled {
            intc.set_enabled(irq, enabled)?;
        }
        Ok(previous)
    })
}

pub(super) fn enable_cascade() {
    if runtime().is_some() {
        super::boot_irq_set_enable(someboot::irq::IrqId::new(EIOINTC_CPU_IRQ), true);
    }
}

pub fn claim_irq() -> Option<EioVector> {
    runtime().and_then(|runtime| runtime.cpu_interface.claim())
}

pub fn irq_id(vector: EioVector) -> Option<crate::irq::IrqId> {
    runtime().map(|runtime| {
        crate::irq::IrqId::new(runtime.domain, crate::irq::HwIrq(vector.raw() as u32))
    })
}

pub(super) fn domain() -> Option<crate::irq::IrqDomainId> {
    runtime().map(|runtime| runtime.domain)
}

fn runtime() -> Option<&'static EioRuntime> {
    RUNTIME.get()
}

fn probe_eiointc_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    register_eiointc(probe.into_platform_device())
}

fn probe_eiointc_acpi(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    if probe.info().root.routing().pch_pics().is_empty() {
        return Err(OnProbeError::NotMatch);
    }
    register_eiointc(probe.into_platform_device())
}

fn register_eiointc(dev: PlatformDevice) -> Result<(), OnProbeError> {
    // The public domain registry owns controller-instance identity. The
    // private runtime below only keeps the single hard-IRQ CPU interface.
    if !crate::irq::domains_by_kind(crate::irq::IrqDomainKind::LoongArchEioIntc).is_empty() {
        return Err(OnProbeError::other(
            "Loongson EIOINTC is already registered",
        ));
    }

    let config = EioIntcConfig::new(EIOINTC_VECTOR_COUNT)
        .map_err(|error| OnProbeError::other(format!("invalid EIOINTC config: {error}")))?;
    let EioIntcParts {
        controller,
        cpu_interface,
    } = EioIntcParts::new(NativeIocsr, config)
        .map_err(|error| OnProbeError::other(format!("failed to initialize EIOINTC: {error}")))?;
    let domain = crate::irq::register_root(
        dev.descriptor.device_id(),
        crate::irq::IrqDomainKind::LoongArchEioIntc,
        None,
    )
    .map_err(|error| {
        OnProbeError::other(format!("failed to register EIOINTC domain: {error:?}"))
    })?;

    dev.register(rdif_intc::Intc::new(domain, controller));
    let _ = RUNTIME.call_once(|| EioRuntime {
        domain,
        cpu_interface,
    });
    Ok(())
}
