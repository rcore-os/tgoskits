//! ESP32-S31 陷阱源分发：本地定时器、门铃 IPI 与外部 CLIC 输入。
//!
//! 该板运行在 S 模式 CLIC 下，`scause` 的 [30:12] 位携带 CLIC 电平，
//! 正常原因号只占低 12 位，与 PLIC 机器上的原因号不同。

use crate::irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqError, IrqId, IrqSource};

use super::clic;

/// `scause` 的中断标志位。
const INTERRUPT_BIT: usize = 1 << (usize::BITS as usize - 1);
/// CLIC 模式下原因号的有效位。
const CLIC_CAUSE_MASK: usize = 0xfff;

/// S 模式定时器：CLIC 本地输入 5。
pub(super) const TIMER_CLIC_ID: usize = 5;
/// 核间中断：CLIC 本地输入 16（输入 1 在该芯片上不参与仲裁）。
pub(super) const IPI_CLIC_ID: usize = 16;
/// UART0：矩阵源 9 → CLIC 输入 32。
pub(super) const UART_CLIC_ID: usize = 32;
const UART_MATRIX_SOURCE: usize = 9;
/// GMAC SBD：矩阵源 98 → CLIC 输入 36，高电平有效。
pub(super) const EMAC_CLIC_ID: usize = 36;
const EMAC_MATRIX_SOURCE: usize = 98;

/// 一次中断事务。该板的外部输入是水平触发，源撤销即自动清挂起，
/// 因此没有 PLIC 那样的 claim/complete 需要延后完成。
pub struct ActiveIrq {
    id: IrqId,
}

impl ActiveIrq {
    pub(super) const fn id(&self) -> IrqId {
        self.id
    }
}

pub(super) fn systick_irq() -> IrqId {
    IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(TIMER_CLIC_ID as u32))
}

pub(super) fn ipi_irq() -> IrqId {
    IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(IPI_CLIC_ID as u32))
}

fn is_external(cause: usize) -> bool {
    (clic::EXT_IRQ_BASE..clic::NR_IRQS).contains(&cause)
}

fn raw_sbi(text: &[u8]) {
    for &byte in text {
        // SAFETY: SBI DBCN console_write_byte (EID 0x4442434E, FID 2).
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a0") byte as usize,
                in("a1") 0usize,
                in("a2") 0usize,
                in("a6") 2usize,
                in("a7") 0x4442_434Eusize,
                options(nostack),
            );
        }
    }
}

pub(super) fn begin_irq(raw: usize) -> Option<ActiveIrq> {
    if raw & INTERRUPT_BIT == 0 {
        return None;
    }
    let cause = raw & CLIC_CAUSE_MASK;
    let id = match cause {
        TIMER_CLIC_ID => systick_irq(),
        IPI_CLIC_ID => ipi_irq(),
        cause if is_external(cause) => {
            IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(cause as u32))
        }
        cause => {
            warn!("unsupported CLIC interrupt input {cause}");
            // 屏蔽未知输入，避免持续打断控制台。
            clic::set_enabled(cause, false);
            return None;
        }
    };
    Some(ActiveIrq { id })
}

/// 清除本 hart 的门铃，使 CLIC 输入 16 撤销。
pub(super) fn acknowledge_ipi() {
    let Some(cpu) = crate::cpu::current_cpu_idx() else {
        warn!("cannot acknowledge IPI before the CPU identity is available");
        return;
    };
    let Some(hart) = someboot::smp::cpu_idx_to_id(cpu) else {
        warn!("cannot resolve the physical hart id of CPU {cpu}");
        return;
    };
    clic::set_doorbell(hart, false);
}

/// 通过 HP_SYS 门铃向目标 CPU 发送核间中断。
pub(super) fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
    let hart = someboot::smp::cpu_idx_to_id(cpu_id).ok_or(IrqError::InvalidCpu)?;
    // 门铃只是 doorbell：先发布共享内存，再写 MMIO，避免 RVWMO 下目标
    // hart 先观察到 MMIO 而看不到工作项。
    ax_cpu::barrier::data_fence();
    clic::set_doorbell(hart, true);
    Ok(())
}

fn matrix_source(clic_id: usize) -> Option<usize> {
    match clic_id {
        UART_CLIC_ID => Some(UART_MATRIX_SOURCE),
        EMAC_CLIC_ID => Some(EMAC_MATRIX_SOURCE),
        _ => None,
    }
}

fn current_hart() -> Result<usize, IrqError> {
    let cpu = crate::cpu::current_cpu_idx().ok_or(IrqError::InvalidCpu)?;
    someboot::smp::cpu_idx_to_id(cpu).ok_or(IrqError::InvalidCpu)
}

pub(super) fn set_enable(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
    if irq.domain != CPU_LOCAL_IRQ_DOMAIN {
        return Err(IrqError::InvalidIrq);
    }
    let cause = irq.hwirq.0 as usize;
    match cause {
        // 定时器与 IPI 由平台自己维护。
        TIMER_CLIC_ID | IPI_CLIC_ID => Ok(()),
        UART_CLIC_ID => {
            // 共享的 UART 中断在任一 CPU 上都能唤醒 TTY 读者，但矩阵路由
            // 只存在于启动 hart 的块里，因此在非 CPU0 上不重复配置。
            raw_sbi(if enabled { b"[SE-en]" } else { b"[SE-dis]" });
            let cpu = crate::cpu::current_cpu_idx().ok_or(IrqError::InvalidCpu)?;
            info!(
                "somehal UART irq set_enable: enabled={} cpu={} hart={:?}",
                enabled,
                cpu,
                current_hart()
            );
            if cpu != 0 {
                raw_sbi(b"[SE-skip]");
                return Ok(());
            }
            if enabled {
                let hart = current_hart()?;
                clic::route(UART_MATRIX_SOURCE, UART_CLIC_ID, hart);
            }
            clic::set_enabled(cause, enabled);
            Ok(())
        }
        cause if is_external(cause) => {
            if enabled && let Some(source) = matrix_source(cause) {
                let hart = current_hart()?;
                clic::route(source, cause, hart);
            }
            clic::set_enabled(cause, enabled);
            Ok(())
        }
        _ => Err(IrqError::InvalidIrq),
    }
}

pub(super) fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
    match source {
        IrqSource::ControllerLine { domain, hwirq } if domain == CPU_LOCAL_IRQ_DOMAIN => {
            let cause = hwirq.0 as usize;
            if cause != 0 && cause < clic::NR_IRQS {
                Ok(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, hwirq))
            } else {
                Err(IrqError::InvalidIrq)
            }
        }
        IrqSource::ControllerLine { .. } => Err(IrqError::InvalidIrq),
        IrqSource::AcpiGsi(_) | IrqSource::AcpiGsiRoute(_) => Err(IrqError::Unsupported),
    }
}

/// 在当前 hart 上初始化本地 CLIC。全局中断此时仍关闭。
pub(super) fn init_cpu(cpu_idx: usize) {
    let Some(hart) = someboot::smp::cpu_idx_to_id(cpu_idx) else {
        warn!("cannot resolve the physical hart id of CPU {cpu_idx}; skip CLIC setup");
        return;
    };
    clic::init_local(hart);
    if cpu_idx == 0 {
        // 启动 hart 负责 UART0：矩阵源只在它的块里建立路由。
        // 先关掉固件可能打开的 UART RX 中断使能，避免内核 IRQ 动作尚未
        // 注册时 FIFO 里的残余字节触发未处理中断风暴；等 serial runtime
        // 注册并启用 IRQ 动作后，再由驱动重新打开 RX 中断。
        let uart = someboot::mem::__io(0x2038_a000) as *mut u32;
        unsafe {
            core::ptr::write_volatile(uart.add(0x0c / 4), 0);
            core::ptr::write_volatile(uart.add(0x10 / 4), 0x101);
        }
        clic::route(UART_MATRIX_SOURCE, UART_CLIC_ID, hart);
        clic::set_enabled(UART_CLIC_ID, true);
    }
}
