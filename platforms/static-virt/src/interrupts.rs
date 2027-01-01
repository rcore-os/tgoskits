//! GICv2 controller for the single-CPU QEMU virt example.

use arceos::{
    irq,
    platform::{
        self,
        irq::{
            CpuId, HwIrq, IpiTarget, IrqAffinity, IrqDomainId, IrqError, IrqId, IrqIf, IrqOrigin,
            IrqSource, IrqTrigger, TrapVector,
        },
    },
};

const GICD: usize = 0x0800_0000;
const GICC: usize = 0x0801_0000;
const IPI_LINE: u32 = 0;

pub(super) const GIC_DOMAIN: IrqDomainId = IrqDomainId(1);
pub(super) const UART_LINE: u32 = 33;

pub(super) struct GicV2;

impl IrqIf for GicV2 {
    fn prepare(_vector: TrapVector) {}

    fn init_boot_irqs(cpu_id: usize) -> Result<(), IrqError> {
        if cpu_id != 0 {
            return Err(IrqError::InvalidCpu);
        }
        write(GICC, 0);
        write(GICD, 0);
        let banks = (read(GICD + 4) & 31) as usize + 1;
        for bank in 0..banks {
            write(GICD + 0x180 + bank * 4, u32::MAX);
            write(GICD + 0x280 + bank * 4, u32::MAX);
        }
        for line in [IPI_LINE, super::timer::TIMER_LINE, UART_LINE] {
            write_byte(GICD + 0x400 + line as usize, 0x80);
        }
        write_byte(GICD + 0x800 + UART_LINE as usize, 1);
        write(GICC + 4, 0xff);
        write(GICD, 1);
        write(GICC, 1);
        Ok(())
    }

    fn set_enable(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
        let number = line(irq)?;
        if number == IPI_LINE {
            // GICv2 SGI enable bits are read-as-one/write-ignored.
            return if enabled {
                Ok(())
            } else {
                Err(IrqError::Unsupported)
            };
        }
        let register = if enabled { 0x100 } else { 0x180 };
        write(
            GICD + register + (number as usize / 32) * 4,
            1 << (number % 32),
        );
        Ok(())
    }

    fn set_trigger(irq: IrqId, trigger: IrqTrigger) -> Result<(), IrqError> {
        let number = line(irq)?;
        // Both external lines are physically level-triggered on this board,
        // while the GIC's software-generated interrupt has a fixed edge.
        match (number == IPI_LINE, trigger) {
            (true, IrqTrigger::Edge) | (false, IrqTrigger::Level) => Ok(()),
            _ => Err(IrqError::Unsupported),
        }
    }

    fn reachable_cpus(irq: IrqId) -> Result<irq::CpuMask, IrqError> {
        line(irq)?;
        Ok(irq::CpuMask::from_cpu(CpuId(0)))
    }

    fn global_state(irq: IrqId) -> Result<irq::IrqLineState, IrqError> {
        let number = line(irq)?;
        if number != UART_LINE {
            return Err(IrqError::InvalidIrq);
        }
        // The only SPI is permanently routed to CPU 0. Read its enable bit
        // from GICD_ISENABLER without changing the controller.
        let enabled = read(GICD + 0x100 + (number as usize / 32) * 4) & (1 << (number % 32)) != 0;
        Ok(irq::IrqLineState {
            affinity: IrqAffinity::Fixed(CpuId(0)),
            enabled,
        })
    }

    fn set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        line(irq)?;
        match affinity {
            IrqAffinity::Any | IrqAffinity::Fixed(CpuId(0)) => Ok(()),
            _ => Err(IrqError::InvalidCpu),
        }
    }

    fn handle(_vector: TrapVector, origin: IrqOrigin) -> Option<IrqId> {
        let claim = read(GICC + 0x0c);
        let number = claim & 1023;
        if number >= 1020 {
            return None;
        }
        let id = IrqId::new(GIC_DOMAIN, HwIrq(number));
        if number == IPI_LINE {
            irq::dispatch_ipi_irq_on(id, CpuId(0), origin, || complete(claim));
        } else {
            irq::dispatch_irq_on(id, CpuId(0), origin);
            complete(claim);
        }
        Some(id)
    }

    fn send_ipi(irq: IrqId, target: IpiTarget) -> Result<(), IrqError> {
        if line(irq)? != IPI_LINE {
            return Err(IrqError::InvalidIrq);
        }
        if !matches!(target, IpiTarget::Current | IpiTarget::Cpu(CpuId(0))) {
            return Err(IrqError::InvalidCpu);
        }
        platform::arch::barrier::data_fence();
        write(GICD + 0xf00, 2 << 24);
        Ok(())
    }

    fn ipi_irq() -> IrqId {
        IrqId::new(GIC_DOMAIN, HwIrq(IPI_LINE))
    }

    fn resolve_source(source: IrqSource) -> Result<IrqId, IrqError> {
        match source {
            IrqSource::ControllerLine { domain, hwirq } => {
                let id = IrqId::new(domain, hwirq);
                line(id)?;
                Ok(id)
            }
            _ => Err(IrqError::Unsupported),
        }
    }

    fn resolve_percpu(hwirq: HwIrq) -> Result<IrqId, IrqError> {
        match hwirq.0 {
            IPI_LINE | super::timer::TIMER_LINE => Ok(IrqId::new(GIC_DOMAIN, hwirq)),
            _ => Err(IrqError::InvalidIrq),
        }
    }
}

fn complete(claim: u32) {
    // Finish device-side acknowledgement before deactivating a level source.
    platform::arch::barrier::data_fence();
    write(GICC + 0x10, claim);
}

fn line(id: IrqId) -> Result<u32, IrqError> {
    match (id.domain, id.hwirq.0) {
        (GIC_DOMAIN, number @ (IPI_LINE | super::timer::TIMER_LINE | UART_LINE)) => Ok(number),
        _ => Err(IrqError::InvalidIrq),
    }
}

fn read(address: usize) -> u32 {
    // SAFETY: each caller uses an aligned register of the fixed GICv2 mapping.
    unsafe { core::ptr::with_exposed_provenance::<u32>(address).read_volatile() }
}

fn write(address: usize, value: u32) {
    // SAFETY: each caller uses an aligned register of the fixed GICv2 mapping.
    unsafe { core::ptr::with_exposed_provenance_mut::<u32>(address).write_volatile(value) };
}

fn write_byte(address: usize, value: u8) {
    // SAFETY: the GIC priority and target registers permit byte writes.
    unsafe { core::ptr::with_exposed_provenance_mut::<u8>(address).write_volatile(value) };
}
