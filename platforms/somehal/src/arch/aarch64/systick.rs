//! ARM generic timer interrupt discovery and configuration.

use ax_lazyinit::OnceLock;
use rdif_intc::Intc;
use rdrive::{
    module_driver,
    probe::{
        OnProbeError,
        acpi::{AcpiIrqTrigger, ArmGenericTimerKind},
    },
    register::{ProbeAcpi, ProbeFdt},
};
use someboot::timer::{ArchTimerMode, aarch64_timer_irq_index, aarch64_timer_mode};

use crate::irq::{HwIrq, IrqId, IrqTrigger};

#[derive(Clone, Copy, PartialEq, Eq)]
struct TimerInterrupt {
    id: IrqId,
    trigger: Option<IrqTrigger>,
}

static TIMER_IRQ: OnceLock<TimerInterrupt> = OnceLock::new();

/// Returns the framework IRQ identifier of the discovered ARMv8 system timer.
///
/// Panics if the timer interrupt has not been discovered and published yet.
pub fn systick_irq() -> IrqId {
    TIMER_IRQ.get().expect("systick irq is not initialized").id
}

module_driver!(
    name: "ARMv8 Timer",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::TIMER,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["arm,armv8-timer"],
            on_probe: probe_fdt
        },
        ProbeKind::Acpi { ids: &[], on_probe: probe_acpi },
    ],
);

pub(crate) fn setup_systick_irq() {
    let TimerInterrupt { id, trigger } = *TIMER_IRQ.get().expect("systick irq is not initialized");
    if let Some(trigger) = trigger
        && let Err(err) = super::gic::irq_set_trigger(id, trigger)
    {
        warn!("failed to configure ARMv8 timer IRQ {id:?}: {err:?}");
        return;
    }
    if let Err(err) = super::gic::irq_set_enable(id, true) {
        warn!("failed to enable ARMv8 timer IRQ {id:?}: {err:?}");
    }
}

fn probe_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (fdt, dev) = probe.into_parts();
    let intc_id = dev.descriptor.irq_parent.unwrap();

    let mut intc = rdrive::get::<Intc>(intc_id).unwrap().lock().unwrap();
    let interrupts = fdt.interrupts();

    let irq_idx = aarch64_timer_irq_index(aarch64_timer_mode());
    let irq = &interrupts[irq_idx].specifier;
    let translation = intc
        .translate_fdt(irq)
        .map_err(|err| OnProbeError::other(alloc::format!("invalid timer IRQ: {err:?}")))?;
    intc.configure(&translation).map_err(|err| {
        OnProbeError::other(alloc::format!("failed to configure timer IRQ: {err:?}"))
    })?;
    publish(TimerInterrupt {
        id: translation.id,
        trigger: None,
    })
}

fn probe_acpi(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let mode = aarch64_timer_mode();
    let kind = match mode {
        ArchTimerMode::El1Phys => ArmGenericTimerKind::El1Physical,
        ArchTimerMode::El1Virt => ArmGenericTimerKind::El1Virtual,
        ArchTimerMode::El2HypPhys => ArmGenericTimerKind::El2Physical,
    };
    let resource = probe
        .info()
        .root
        .arm_generic_timer_irq(kind)
        .map_err(|error| OnProbeError::other(alloc::format!("invalid GTDT for {mode:?}: {error}")))?
        .ok_or(OnProbeError::NotMatch)?;
    let id = super::gic_irq_id_checked(HwIrq(resource.gsi)).map_err(|error| {
        OnProbeError::other(alloc::format!("no GIC domain for GTDT timer: {error:?}"))
    })?;
    let trigger = match resource.trigger {
        AcpiIrqTrigger::Edge => IrqTrigger::Edge,
        AcpiIrqTrigger::Level => IrqTrigger::Level,
    };
    super::gic::irq_set_trigger(id, trigger).map_err(|error| {
        OnProbeError::other(alloc::format!("cannot configure GTDT timer IRQ: {error:?}"))
    })?;
    publish(TimerInterrupt {
        id,
        trigger: Some(trigger),
    })?;
    info!("ARMv8 timer: using ACPI GTDT {mode:?} PPI {}", resource.gsi);
    Ok(())
}

fn publish(timer: TimerInterrupt) -> Result<(), OnProbeError> {
    if *TIMER_IRQ.call_once(|| timer) != timer {
        return Err(OnProbeError::other("conflicting ARMv8 timer interrupts"));
    }
    debug!("Armv8 timer irq: {:?}", timer.id);
    Ok(())
}
