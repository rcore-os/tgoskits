//! RISC-V platform integration for CPU-local, PLIC, AIA, and timer interrupts.

use crate::{
    common::PlatOp,
    irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqError, IrqId, IrqSource},
};

#[cfg(target_arch = "riscv64")]
mod aia;
mod irq;
mod plic;

#[cfg(target_arch = "riscv32")]
mod clic;
#[cfg(target_arch = "riscv64")]
pub(crate) use irq::ExternalIrqClaim;

#[cfg(target_arch = "riscv32")]
use crate::irq_routing::riscv_cpu_local_hwirq_is_clic_external;
use crate::irq_routing::{
    RISCV_S_SOFT_CAUSE, riscv_cpu_local_hwirq_is_valid, riscv_local_irq_raw,
    riscv_resolve_controller_line,
};

fn clic_active() -> bool {
    #[cfg(target_arch = "riscv32")]
    {
        clic::is_active()
    }
    #[cfg(not(target_arch = "riscv32"))]
    {
        false
    }
}

/// RISC-V platform operations used by the generic IRQ framework.
pub struct Plat;

#[cfg(target_arch = "riscv64")]
pub(crate) fn take_external_claim(
    active: &mut irq::ActiveIrq,
) -> Option<crate::irq::RiscvExternalIrqClaim> {
    active.take_external_claim()
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn external_irq_domain() -> Option<crate::irq::IrqDomainId> {
    irq::external_backend().map(irq::ExternalIrqBackend::domain)
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn complete_external_claim(claim: &ExternalIrqClaim) -> bool {
    match claim {
        ExternalIrqClaim::Plic { context, source } => {
            plic::complete_deferred_claim(*context, *source)
        }
        ExternalIrqClaim::Aplic { source } => aia::finish_deferred(*source),
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn activate_guest_aplic_sources(
    sources: &[(u32, Option<rdif_intc::Trigger>)],
    target_cpu: usize,
) -> Result<(), IrqError> {
    aia::activate_guest_sources(sources, target_cpu)
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn activate_guest_plic_sources(
    sources: &[(u32, Option<rdif_intc::Trigger>)],
    target_cpu: usize,
) -> Result<(), IrqError> {
    plic::activate_guest_sources(sources, target_cpu)
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn claim_host_external_line(irq: IrqId) -> Result<(), IrqError> {
    use crate::irq::{IrqDomainKind, domain_is_kind};

    if domain_is_kind(irq.domain, IrqDomainKind::RiscvPlic) {
        plic::claim_host_line(irq.hwirq)
    } else if domain_is_kind(irq.domain, IrqDomainKind::RiscvAplic) {
        aia::claim_host_line(irq.hwirq)
    } else {
        Ok(())
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn release_host_external_line(irq: IrqId) {
    use crate::irq::{IrqDomainKind, domain_is_kind};

    if domain_is_kind(irq.domain, IrqDomainKind::RiscvPlic) {
        plic::release_host_line(irq.hwirq);
    } else if domain_is_kind(irq.domain, IrqDomainKind::RiscvAplic) {
        aia::release_host_line(irq.hwirq);
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn deactivate_guest_plic_source(source: core::num::NonZeroU32) -> Result<(), IrqError> {
    plic::deactivate_guest_source(source)
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn retire_guest_aplic_source(source: core::num::NonZeroU32) -> Result<(), IrqError> {
    aia::retire_guest_source(source)
}

fn external_backend_for(
    domain: crate::irq::IrqDomainId,
) -> Result<&'static irq::ExternalIrqBackend, IrqError> {
    irq::external_backend()
        .filter(|backend| backend.domain() == domain)
        .ok_or(IrqError::InvalidIrq)
}

fn cpu_hart_from_intc(
    info: &rdrive::register::FdtInfo<'_>,
    phandle: rdrive::Phandle,
) -> Result<usize, rdrive::probe::OnProbeError> {
    use rdrive::probe::OnProbeError;

    let intc = info
        .get_by_phandle(phandle)
        .ok_or_else(|| OnProbeError::other("RISC-V CPU interrupt controller is missing"))?;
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
    if riscv_cpu_local_hwirq_is_valid(hwirq, clic_active()) {
        Ok(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, hwirq))
    } else {
        Err(IrqError::InvalidIrq)
    }
}

impl PlatOp for Plat {
    type ActiveIrq = irq::ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
        if irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            checked_cpu_local_irq(irq.hwirq)?;
            #[cfg(target_arch = "riscv32")]
            if clic::is_active() && riscv_cpu_local_hwirq_is_clic_external(irq.hwirq) {
                ax_cpu::boot::set_clic_input_enabled(irq.hwirq.0 as usize, enable);
                return Ok(());
            }
            return irq::local_irq_set_enable(riscv_local_irq_raw(irq)?, enable);
        }
        external_backend_for(irq.domain)?;
        crate::irq::set_controller_irq_enabled(irq, enable)
    }

    fn irq_set_affinity(irq: IrqId, affinity: crate::irq::IrqAffinity) -> Result<(), IrqError> {
        if irq.domain == CPU_LOCAL_IRQ_DOMAIN {
            #[cfg(target_arch = "riscv32")]
            if clic::is_active() && riscv_cpu_local_hwirq_is_clic_external(irq.hwirq) {
                return match affinity {
                    crate::irq::IrqAffinity::Any => Ok(()),
                    crate::irq::IrqAffinity::Fixed { cpu_id }
                        if crate::cpu::current_cpu_idx() == Some(cpu_id) =>
                    {
                        Ok(())
                    }
                    crate::irq::IrqAffinity::Fixed { .. } => Err(IrqError::Unsupported),
                };
            }
            return Err(IrqError::Unsupported);
        }
        match external_backend_for(irq.domain)? {
            irq::ExternalIrqBackend::Plic(_) => plic::irq_set_affinity(irq, affinity),
            #[cfg(target_arch = "riscv64")]
            irq::ExternalIrqBackend::AplicImsic(_) => aia::irq_set_affinity(irq, affinity),
        }
    }

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq> {
        #[cfg(target_arch = "riscv32")]
        if clic::is_active() {
            let input = raw & 0x0fff;
            match input {
                crate::irq_routing::RISCV_S_SOFT_CAUSE | 16 => {
                    clic::ack(input);
                    return Some(irq::clic_soft_active());
                }
                crate::irq_routing::RISCV_S_TIMER_CAUSE => clic::ack(input),
                input if riscv_cpu_local_hwirq_is_clic_external(HwIrq(input as u32)) => {
                    return Some(irq::clic_external_irq(input));
                }
                other => {
                    clic::ack(other);
                    warn!("CLIC input {other} is not routed");
                    return None;
                }
            }
        }
        irq::begin_irq(raw)
    }

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId {
        active.id()
    }

    fn acknowledge_ipi(_active: &mut Self::ActiveIrq) {
        // `begin_irq` clears SSIP before constructing the active token.
    }

    fn systick_irq() -> IrqId {
        irq::systick_irq()
    }

    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        riscv_resolve_controller_line(
            source,
            || {
                matches!(
                    source,
                    IrqSource::ControllerLine { domain, .. }
                        if external_backend_for(domain).is_ok()
                )
            },
            clic_active(),
        )?;
        match source {
            IrqSource::ControllerLine { domain, hwirq } if domain == CPU_LOCAL_IRQ_DOMAIN => {
                checked_cpu_local_irq(hwirq)
            }
            IrqSource::ControllerLine { domain, hwirq } => {
                match external_backend_for(domain)? {
                    irq::ExternalIrqBackend::Plic(controller) => {
                        controller.validate_hwirq(hwirq)?
                    }
                    #[cfg(target_arch = "riscv64")]
                    irq::ExternalIrqBackend::AplicImsic(controller) => {
                        controller.validate_hwirq(hwirq)?
                    }
                }
                Ok(IrqId::new(domain, hwirq))
            }
            IrqSource::AcpiGsi(_) | IrqSource::AcpiGsiRoute(_) => unreachable!(),
        }
    }

    fn secondary_init() {}

    fn init_boot_irq_cpu(cpu_idx: usize, role: crate::irq::CpuBootRole) {
        #[cfg(target_arch = "riscv32")]
        if matches!(role, crate::irq::CpuBootRole::Primary) {
            clic::init();
            install_s31_icache_sync();
        }
        #[cfg(not(target_arch = "riscv32"))]
        let _ = role;
        irq::init_cpu(cpu_idx);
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

#[cfg(target_arch = "riscv32")]
fn install_s31_icache_sync() {
    let board = rdrive::with_fdt(|fdt| {
        fdt.node(fdt.root_id())
            .is_some_and(|node| node.compatibles().any(|name| name == "espressif,esp32s31"))
    })
    .unwrap_or(false);
    if board {
        ax_cpu::cache::set_icache_sync_hook(s31_icache_sync);
    }
}

/// Vendor SBI cache extension: write back D-cache and invalidate I-cache for a
/// physical range (`size == 0` selects the whole cache).
#[cfg(target_arch = "riscv32")]
fn s31_icache_sync(address: usize, size: usize) {
    // SAFETY: vendor extension 0x09000612 function 4 is present on the board's
    // OpenSBI; the caller owns the reported instruction range.
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") 0x0900_0612usize,
            in("a6") 4usize,
            in("a0") address,
            in("a1") size,
            lateout("a0") _,
            lateout("a1") _,
            lateout("a2") _,
            lateout("a3") _,
            lateout("a4") _,
            lateout("a5") _,
        );
    }
}
