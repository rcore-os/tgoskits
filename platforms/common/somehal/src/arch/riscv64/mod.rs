//! RISC-V platform integration for CPU-local, PLIC, AIA, and timer interrupts.

use crate::{
    common::PlatOp,
    irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqError, IrqId, IrqSource},
};

mod aia;
mod irq;
mod plic;

use crate::irq_routing::{
    RISCV_S_SOFT_CAUSE, riscv_cpu_local_hwirq_is_runtime_irq, riscv_local_irq_raw,
    riscv_resolve_controller_line,
};

/// RISC-V platform operations used by the generic IRQ framework.
pub struct Plat;

/// Opaque owner of one real PLIC hardware completion.
///
/// Only the external-interrupt claim path constructs it; the wrapper in
/// [`crate::irq`] exposes nothing but the host IRQ identity.
pub(crate) type PlicClaimGuard = plic::PlicClaim;

pub(crate) fn take_plic_claim(active: &mut irq::ActiveIrq) -> Option<PlicClaimGuard> {
    active.take_plic_claim()
}

fn cpu_hart_from_intc(
    intc: rdrive::probe::fdt::NodeType<'_>,
) -> Result<usize, rdrive::probe::OnProbeError> {
    use rdrive::probe::OnProbeError;

    let node = intc.as_node();
    if !node
        .compatibles()
        .any(|compatible| compatible == "riscv,cpu-intc")
        || node.get_property("interrupt-controller").is_none()
        || node
            .get_property("#interrupt-cells")
            .and_then(|p| p.get_u32())
            != Some(1)
    {
        return Err(OnProbeError::other(
            "expected a RISC-V CPU interrupt controller with one cell",
        ));
    }
    let cpu = intc
        .parent()
        .ok_or_else(|| OnProbeError::other("RISC-V interrupt controller has no CPU parent"))?;
    if !cpu
        .as_node()
        .get_property("device_type")
        .is_some_and(|p| p.as_str() == Some("cpu"))
    {
        return Err(OnProbeError::other(
            "RISC-V interrupt controller parent is not a CPU",
        ));
    }
    cpu.regs()
        .first()
        .and_then(|reg| usize::try_from(reg.address).ok())
        .ok_or_else(|| OnProbeError::other("RISC-V interrupt controller CPU has no valid hart ID"))
}

fn checked_cpu_local_irq(hwirq: HwIrq) -> Result<IrqId, IrqError> {
    if riscv_cpu_local_hwirq_is_runtime_irq(hwirq) {
        Ok(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, hwirq))
    } else {
        Err(IrqError::InvalidIrq)
    }
}

fn with_external_controller<T>(
    irq: IrqId,
    operation: impl FnOnce(&mut rdif_intc::Intc) -> Result<T, IrqError>,
) -> Result<T, IrqError> {
    if irq.domain == CPU_LOCAL_IRQ_DOMAIN {
        return Err(IrqError::Unsupported);
    }
    if !irq::is_external_domain(irq.domain) {
        return Err(IrqError::InvalidIrq);
    }
    crate::irq::with_intc_by_domain(irq.domain, operation)
}

impl PlatOp for Plat {
    type ActiveIrq = irq::ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
        if irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            return irq::local_irq_set_enable(riscv_local_irq_raw(irq)?, enable);
        }
        if irq::is_external_domain(irq.domain) {
            return crate::irq::set_controller_irq_enabled(irq, enable);
        }
        Err(IrqError::InvalidIrq)
    }

    fn reachable_cpus(irq: IrqId) -> Result<crate::irq::CpuMask, IrqError> {
        with_external_controller(irq, |intc| intc.reachable_cpus(irq))
    }

    fn global_state(irq: IrqId) -> Result<crate::irq::IrqLineState, IrqError> {
        with_external_controller(irq, |intc| intc.global_state(irq))
    }

    fn irq_set_affinity(irq: IrqId, affinity: crate::irq::IrqAffinity) -> Result<(), IrqError> {
        with_external_controller(irq, |intc| intc.set_affinity(irq, affinity))
    }

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq> {
        irq::begin_irq(raw)
    }

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId {
        active.id()
    }

    fn active_irq_is_guest_forwardable(active: &Self::ActiveIrq) -> bool {
        active.has_plic_claim()
    }

    fn acknowledge_ipi(_active: &mut Self::ActiveIrq) {
        // `begin_irq` clears SSIP before constructing the active token.
    }

    fn systick_irq() -> IrqId {
        irq::systick_irq()
    }

    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        riscv_resolve_controller_line(source, || {
            matches!(
                source,
                IrqSource::ControllerLine { domain, .. } if irq::is_external_domain(domain)
            )
        })?;
        match source {
            IrqSource::ControllerLine { domain, hwirq } if domain == CPU_LOCAL_IRQ_DOMAIN => {
                checked_cpu_local_irq(hwirq)
            }
            IrqSource::ControllerLine { domain, hwirq } => {
                let irq = IrqId::new(domain, hwirq);
                crate::irq::validate_controller_irq(irq)?;
                Ok(irq)
            }
            IrqSource::AcpiGsi(_) | IrqSource::AcpiGsiRoute(_) => unreachable!(),
        }
    }

    fn secondary_init() {}

    fn finalize_boot_irq_topology(cpu_idx: usize) -> Result<(), IrqError> {
        plic::finalize_boot_irq_topology(cpu_idx)
    }

    fn init_boot_irq_cpu(cpu_idx: usize, role: crate::irq::CpuBootRole) -> Result<(), IrqError> {
        irq::init_cpu(cpu_idx, role)
    }

    fn send_ipi(irq: IrqId, target: crate::irq::IpiTarget) -> Result<(), IrqError> {
        if irq != Self::ipi_irq() {
            return Err(IrqError::InvalidIrq);
        }
        match target {
            crate::irq::IpiTarget::Current => {
                let cpu = crate::cpu::current_cpu_idx().ok_or(IrqError::InvalidCpu)?;
                irq::send_ipi_to_cpu(cpu)
            }
            crate::irq::IpiTarget::Cpu(cpu) => irq::send_ipi_to_cpu(cpu.0),
        }
    }

    fn ipi_irq() -> IrqId {
        IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(RISCV_S_SOFT_CAUSE as u32))
    }

    fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
        irq::send_ipi_to_cpu(cpu_id)
    }
}
