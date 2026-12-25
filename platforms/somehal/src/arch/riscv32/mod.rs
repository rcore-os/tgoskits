//! RV32 M-mode single-hart interrupt boundary before board IRQ discovery.

use crate::{
    common::PlatOp,
    irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqError, IrqId, IrqSource},
};

const MACHINE_SOFTWARE_CAUSE: u32 = 3;
const MACHINE_TIMER_CAUSE: u32 = 7;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_EXT_START: u32 = 16;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_EXT_END: u32 = 48;
const INTERRUPT_BIT: usize = 1usize << 31;

/// Machine-local interrupt profile without an external controller.
pub struct Plat;

/// An interrupt whose machine-local source is owned by this handler call.
pub struct ActiveIrq(IrqId);

impl PlatOp for Plat {
    type ActiveIrq = ActiveIrq;

    fn irq_set_enable(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
        if irq == Self::systick_irq() {
            if enabled {
                // SAFETY: the boot timer owner installed the trap vector and
                // initialized a deferred comparator before IRQ registration.
                unsafe { ax_cpu::timer::set_irq_enabled(true) };
            } else {
                // SAFETY: disabling MTIE cannot deliver a timer IRQ.
                unsafe { ax_cpu::timer::set_irq_enabled(false) };
            }
            return Ok(());
        }
        #[cfg(feature = "esp32p4-clic")]
        if irq.domain == CPU_LOCAL_IRQ_DOMAIN
            && (P4_CLIC_EXT_START..P4_CLIC_EXT_END).contains(&irq.hwirq.0)
        {
            // SAFETY: caller owns this CLIC external line and registered its handler.
            unsafe { ax_cpu::interrupt::clic_set_ext_irq_enabled(irq.hwirq.0 as usize, enabled) };
            return Ok(());
        }
        Err(IrqError::InvalidIrq)
    }

    fn ipi_irq() -> IrqId {
        IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(MACHINE_SOFTWARE_CAUSE))
    }

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq> {
        if raw & INTERRUPT_BIT == 0 {
            return None;
        }
        let cause = (raw & !INTERRUPT_BIT) as u32;
        match cause {
            MACHINE_TIMER_CAUSE => Some(ActiveIrq(Self::systick_irq())),
            #[cfg(feature = "esp32p4-clic")]
            P4_CLIC_EXT_START..P4_CLIC_EXT_END => {
                Some(ActiveIrq(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(cause))))
            }
            _ => None,
        }
    }

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId {
        active.0
    }
    fn acknowledge_ipi(_active: &mut Self::ActiveIrq) {
        unreachable!("RV32 M-mode single-hart profile has no IPI source")
    }
    fn systick_irq() -> IrqId {
        IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(MACHINE_TIMER_CAUSE))
    }
    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        match source {
            IrqSource::ControllerLine { domain, hwirq }
                if domain == CPU_LOCAL_IRQ_DOMAIN && hwirq.0 == MACHINE_TIMER_CAUSE =>
            {
                Ok(Self::systick_irq())
            }
            #[cfg(feature = "esp32p4-clic")]
            IrqSource::ControllerLine { domain, hwirq }
                if domain == CPU_LOCAL_IRQ_DOMAIN
                    && (P4_CLIC_EXT_START..P4_CLIC_EXT_END).contains(&hwirq.0) =>
            {
                Ok(IrqId::new(domain, hwirq))
            }
            _ => Err(IrqError::Unsupported),
        }
    }
    fn secondary_init() {}
    fn init_boot_irq_cpu(cpu_idx: usize, role: crate::irq::CpuBootRole) {
        assert_eq!(
            cpu_idx, 0,
            "RV32 single-hart profile cannot initialize another CPU"
        );
        assert!(matches!(role, crate::irq::CpuBootRole::Primary));
    }
}
