use ax_irq::{dispatch_ipi_irq_on, dispatch_irq_on, is_cpu_online};
use ax_plat::irq::{
    CpuId, IrqAffinity, IrqError, IrqId, IrqIf, IrqOrigin, IrqSource, IrqTrigger, TrapVector,
};

#[cfg(all(target_arch = "loongarch64", feature = "hv"))]
mod loongarch64_hv;
#[cfg(any(all(target_arch = "riscv64", feature = "hv"), test))]
mod riscv64_hv;
#[cfg(any(all(target_arch = "riscv64", feature = "hv"), test))]
const RISCV_EXTERNAL_SOURCE_COUNT: usize = 1024;

/// Discovered interrupt controllers and IRQ routing.
pub struct InterruptController;

#[cfg(target_arch = "aarch64")]
impl InterruptController {
    /// Checks the active interrupt controller before a single-CPU kernel handoff.
    pub fn check_handoff() -> Result<(), &'static str> {
        somehal::arch::gic::check_handoff()
    }
}

impl IrqIf for InterruptController {
    fn prepare(_vector: TrapVector) {}

    fn init_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
        #[cfg(target_arch = "riscv64")]
        ax_irq::init_host_irq_reservations(
            somehal::irq::claim_host_external_line,
            somehal::irq::release_host_external_line,
        )?;
        somehal::irq::init_boot_irqs(cpu_id)
    }

    #[cfg(feature = "smp")]
    fn init_secondary_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
        somehal::irq::init_secondary_boot_irqs(cpu_id);
        Ok(())
    }

    /// Enables or disables the given IRQ.
    fn set_enable(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
        somehal::irq::irq_set_enable(irq, enabled)
    }

    fn set_trigger(irq: IrqId, trigger: IrqTrigger) -> Result<(), IrqError> {
        #[cfg(target_arch = "aarch64")]
        {
            let trigger = match trigger {
                IrqTrigger::Edge => somehal::irq::IrqTrigger::Edge,
                IrqTrigger::Level => somehal::irq::IrqTrigger::Level,
            };
            somehal::arch::gic::irq_set_trigger(irq, trigger)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = (irq, trigger);
            Err(IrqError::Unsupported)
        }
    }

    fn set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        let affinity = match affinity {
            IrqAffinity::Any => somehal::irq::IrqAffinity::Any,
            IrqAffinity::Fixed(cpu) => somehal::irq::IrqAffinity::Fixed { cpu_id: cpu.0 },
        };
        somehal::irq::irq_set_affinity(irq, affinity)
    }

    /// Handles the IRQ.
    fn handle(vector: TrapVector, origin: IrqOrigin) -> Option<IrqId> {
        let irq = {
            let mut active = somehal::irq::begin_irq(vector.0)?;
            let irq = active.id();

            #[cfg(all(target_arch = "riscv64", feature = "hv"))]
            if riscv64_hv::forward_guest_claim(&mut active, irq) {
                return Some(irq);
            }

            let cpu = current_irq_cpu();
            let outcome = if irq == somehal::irq::ipi_irq() {
                dispatch_ipi_irq_on(irq, cpu, origin, || active.acknowledge_ipi())
            } else {
                dispatch_irq_on(irq, cpu, origin)
            };
            if !outcome.handled {
                #[cfg(all(target_arch = "loongarch64", feature = "hv"))]
                if is_loongarch_guest_forwardable(irq)
                    && loongarch64_hv::inject_virtual_irq(irq.hwirq.0 as usize)
                {
                    return Some(irq);
                }

                if outcome.called == 0 {
                    warn!("Unhandled IRQ {irq:?} on CPU {}", cpu.0);
                } else {
                    debug!("Spurious IRQ {irq:?}");
                }
            }
            irq
        };
        Some(irq)
    }

    fn send_ipi(id: IrqId, target: ax_plat::irq::IpiTarget) -> Result<(), IrqError> {
        let target = match target {
            ax_plat::irq::IpiTarget::Current => somehal::irq::IpiTarget::Current,
            ax_plat::irq::IpiTarget::Cpu(cpu) => {
                if cpu.0 >= ax_percpu::cpu_num() {
                    return Err(IrqError::InvalidCpu);
                }
                if !is_cpu_online(cpu.0) {
                    return Err(IrqError::CpuOffline);
                }
                somehal::irq::IpiTarget::Cpu(somehal::irq::CpuId(cpu.0))
            }
        };
        somehal::irq::send_ipi(id, target)
    }

    fn ipi_irq() -> IrqId {
        somehal::irq::ipi_irq()
    }

    fn resolve_source(source: IrqSource) -> Result<IrqId, IrqError> {
        somehal::irq::resolve_irq_source(source)
    }

    fn resolve_percpu(hwirq: ax_plat::irq::HwIrq) -> Result<IrqId, IrqError> {
        #[cfg(target_arch = "aarch64")]
        {
            let parent = somehal::irq::aarch64_gic_irq_id_checked(hwirq)?;
            Ok(somehal::irq::resolve_irq_route(parent))
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Ok(IrqId::new(somehal::irq::CPU_LOCAL_IRQ_DOMAIN, hwirq))
        }
    }
}

fn current_irq_cpu() -> CpuId {
    CpuId(ax_percpu::this_cpu_id())
}

#[cfg(any(all(target_arch = "riscv64", feature = "hv"), test))]
fn external_source_index(irq: IrqId, active: Option<somehal::irq::IrqDomainId>) -> Option<usize> {
    let source = irq.hwirq.0 as usize;
    (Some(irq.domain) == active && (1..RISCV_EXTERNAL_SOURCE_COUNT).contains(&source))
        .then_some(source)
}

#[cfg(all(target_arch = "loongarch64", feature = "hv"))]
fn is_loongarch_guest_forwardable(irq: IrqId) -> bool {
    somehal::irq::domain_is_kind(irq.domain, somehal::irq::IrqDomainKind::LoongArchEioIntc)
        || somehal::irq::domain_is_kind(irq.domain, somehal::irq::IrqDomainKind::LoongArchPchPic)
}

#[cfg(test)]
mod tests {
    use ax_plat::irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqDomainId, IrqId};

    #[test]
    fn only_real_plic_sources_have_virtual_irq_source_index() {
        let domain = IrqDomainId(1);
        let irq = IrqId::new(domain, HwIrq(2));
        let index = |irq| super::external_source_index(irq, Some(domain));
        assert_eq!(super::external_source_index(irq, None), None);
        assert_eq!(index(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(2))), None);
        assert_eq!(index(IrqId::new(IrqDomainId(2), HwIrq(2))), None);
        assert_eq!(index(irq), Some(2));

        let reserved = IrqId::new(irq.domain, HwIrq(0));
        assert_eq!(index(reserved), None);

        let out_of_range = IrqId::new(irq.domain, HwIrq(super::RISCV_EXTERNAL_SOURCE_COUNT as u32));
        assert_eq!(index(out_of_range), None);
    }
}
