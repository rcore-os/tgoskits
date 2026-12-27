//! AArch64 platform integration for the GIC and ARM generic timer.

use crate::{
    common::PlatOp,
    irq::{HwIrq, IrqError, IrqId, IrqSource},
};

/// GIC interrupt-controller integration for AArch64.
pub mod gic;
/// ARM generic timer interrupt discovery and configuration.
pub mod systick;

/// AArch64 platform operations used by the generic IRQ framework.
pub struct Plat;

fn gic_domain() -> crate::irq::IrqDomainId {
    gic::published_domain().expect("AArch64 GIC IRQ domain is not published")
}

fn is_gic_domain(domain: crate::irq::IrqDomainId) -> bool {
    gic::owns_domain(domain)
}

pub(crate) fn gic_irq_id(hwirq: HwIrq) -> IrqId {
    IrqId::new(gic_domain(), hwirq)
}

pub(crate) fn gic_irq_id_checked(hwirq: HwIrq) -> Result<IrqId, IrqError> {
    gic::published_domain()
        .map(|domain| IrqId::new(domain, hwirq))
        .ok_or(IrqError::Unsupported)
}

impl PlatOp for Plat {
    type ActiveIrq = gic::ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
        if is_gic_domain(irq.domain) {
            return gic::irq_set_enable(irq, enable);
        }
        crate::irq::route::with_control_target(irq, |parent| gic::irq_set_enable(parent, enable))
    }

    fn reachable_cpus(irq: IrqId) -> Result<crate::irq::CpuMask, IrqError> {
        crate::irq::route::with_control_target(irq, gic::reachable_cpus)
    }

    fn global_state(irq: IrqId) -> Result<crate::irq::IrqLineState, IrqError> {
        crate::irq::route::with_control_target(irq, gic::global_state)
    }

    fn irq_set_affinity(irq: IrqId, affinity: crate::irq::IrqAffinity) -> Result<(), IrqError> {
        if is_gic_domain(irq.domain) {
            return gic::irq_set_affinity(irq, affinity);
        }
        crate::irq::route::with_control_target(irq, |parent| {
            gic::irq_set_affinity(parent, affinity)
        })
    }

    fn send_ipi(irq: IrqId, target: crate::irq::IpiTarget) -> Result<(), IrqError> {
        if !is_gic_domain(irq.domain) {
            return Err(IrqError::InvalidIrq);
        }
        gic::send_ipi((irq.hwirq.0 as usize).into(), target)
    }

    fn ipi_irq() -> IrqId {
        gic_irq_id(HwIrq(0))
    }

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq> {
        let _ = raw;
        gic::begin_irq()
    }

    fn resolve_active_irq(physical: IrqId) -> Option<crate::irq::route::ResolvedIrq> {
        gic::resolve_active_irq(physical)
    }

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId {
        let raw: usize = active.id().into();
        gic_irq_id(HwIrq(raw as u32))
    }

    fn acknowledge_ipi(active: &mut Self::ActiveIrq) {
        active.acknowledge_ipi();
    }

    fn systick_irq() -> IrqId {
        systick::systick_irq()
    }

    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        let id = match source {
            IrqSource::ControllerLine { domain, hwirq } if is_gic_domain(domain) => {
                IrqId::new(domain, hwirq)
            }
            IrqSource::ControllerLine { .. } => return Err(IrqError::InvalidIrq),
            IrqSource::AcpiGsi(gsi) => gic_irq_id_checked(HwIrq(gsi))?,
            IrqSource::AcpiGsiRoute(route) => gic_irq_id_checked(HwIrq(route.gsi))?,
        };
        gic::validate_line(id)?;
        Ok(id)
    }

    fn secondary_init() {}

    fn init_boot_irq_cpu(cpu_idx: usize, role: crate::irq::CpuBootRole) -> Result<(), IrqError> {
        match role {
            crate::irq::CpuBootRole::Primary => {}
            crate::irq::CpuBootRole::Secondary => {
                gic::init_cpu(cpu_idx)?;
                systick::setup_systick_irq();
            }
        }
        Ok(())
    }
}
