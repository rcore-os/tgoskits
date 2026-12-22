//! ESP32-S31（RV32）平台后端：S 模式 CLIC + HP_SYS 门铃 IPI + SBI 定时器。
//!
//! 该板没有设备树，也没有 PLIC/AIA：外部中断走「中断矩阵 → CLIC 输入」，
//! 本地定时器由 SBI TIME 扩展武装，核间中断用 HP_SYS 门铃寄存器。

use crate::{
    common::PlatOp,
    irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqError, IrqId, IrqSource},
};

mod clic;
pub mod exec_cache;
mod irq;
pub mod timer;

pub struct Plat;

impl PlatOp for Plat {
    type ActiveIrq = irq::ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
        irq::set_enable(irq, enable)
    }

    fn irq_set_affinity(irq: IrqId, affinity: crate::irq::IrqAffinity) -> Result<(), IrqError> {
        // 中断矩阵只在启动 hart（CPU0）上配置路由；其余固定亲和性仍不支持。
        match affinity {
            crate::irq::IrqAffinity::Any => Ok(()),
            crate::irq::IrqAffinity::Fixed { cpu_id: 0 }
                if irq.domain == crate::irq::CPU_LOCAL_IRQ_DOMAIN =>
            {
                Ok(())
            }
            crate::irq::IrqAffinity::Fixed { .. } => Err(IrqError::Unsupported),
        }
    }

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq> {
        irq::begin_irq(raw)
    }

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId {
        active.id()
    }

    fn acknowledge_ipi(_active: &mut Self::ActiveIrq) {
        irq::acknowledge_ipi();
    }

    fn systick_irq() -> IrqId {
        irq::systick_irq()
    }

    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        irq::resolve_irq_source(source)
    }

    fn secondary_init() {}

    fn init_boot_irq_cpu(cpu_idx: usize, _role: crate::irq::CpuBootRole) {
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
        IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(irq::IPI_CLIC_ID as u32))
    }

    fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
        irq::send_ipi_to_cpu(cpu_id)
    }
}
