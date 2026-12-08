use ax_plat::irq::*;
use somehal::timer::{self, VECTOR};

const TIMER: IrqId = IrqId::new(IrqDomainId(0), HwIrq(VECTOR as u32));

use super::Machine;

#[ax_plat::impl_plat_interface]
impl ax_plat::irq::IrqIf for Machine {
    fn prepare(_vector: TrapVector) {}
    fn init_boot_irqs(_cpu_id: usize) -> Result<(), IrqError> {
        Ok(())
    }
    fn set_enable(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
        if irq != TIMER {
            return Err(IrqError::InvalidIrq);
        }
        timer::set_irq_enabled(enabled);
        Ok(())
    }
    fn set_trigger(irq: IrqId, trigger: IrqTrigger) -> Result<(), IrqError> {
        if irq == TIMER && trigger == IrqTrigger::Level {
            Ok(())
        } else {
            Err(IrqError::Unsupported)
        }
    }
    fn set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        if irq == TIMER && matches!(affinity, IrqAffinity::Any | IrqAffinity::Fixed(CpuId(0))) {
            Ok(())
        } else {
            Err(IrqError::Unsupported)
        }
    }
    fn handle(vector: TrapVector, origin: IrqOrigin) -> Option<IrqId> {
        if vector.0 == timer::CHECKPOINT_VECTOR {
            timer::handle_checkpoint();
            return Some(IrqId::new(IrqDomainId(0), HwIrq(vector.0 as u32)));
        }
        if vector.0 != VECTOR {
            return None;
        }
        ax_plat::irq::dispatch_irq(TIMER, origin);
        Some(TIMER)
    }
    fn send_ipi(_irq_num: IrqId, _target: IpiTarget) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }
    fn ipi_irq() -> IrqId {
        IrqId::new(IrqDomainId(0), HwIrq(3))
    }
    fn resolve_source(source: IrqSource) -> Result<IrqId, IrqError> {
        match source {
            IrqSource::ControllerLine { domain, hwirq } if IrqId::new(domain, hwirq) == TIMER => {
                Ok(TIMER)
            }
            _ => Err(IrqError::NotFound),
        }
    }
    fn resolve_percpu(hwirq: HwIrq) -> Result<IrqId, IrqError> {
        if hwirq == TIMER.hwirq {
            Ok(TIMER)
        } else {
            Err(IrqError::NotFound)
        }
    }
}
