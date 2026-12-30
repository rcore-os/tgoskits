use irq_framework::{CpuMask, IrqError, IrqId, IrqSource};
use rdrive::probe::OnProbeError;
use someboot::{ArchTrait, PagingError};

use crate::setup::MmioRaw;

pub(crate) trait PlatOp {
    type ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError>;

    fn reachable_cpus(irq: IrqId) -> Result<CpuMask, IrqError>;

    fn global_state(irq: IrqId) -> Result<crate::irq::IrqLineState, IrqError>;

    fn irq_set_affinity(_irq: IrqId, _affinity: crate::irq::IrqAffinity) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    fn send_ipi(_irq: IrqId, _target: crate::irq::IpiTarget) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    fn ipi_irq() -> IrqId;

    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq>;

    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId;

    /// Resolve using only the controller's published routing capability.
    fn resolve_active_irq(physical: IrqId) -> Option<crate::irq::route::ResolvedIrq> {
        Some(crate::irq::route::ResolvedIrq::direct(physical))
    }

    /// Returns whether the claimed interrupt may be forwarded to a guest.
    ///
    /// Architectures that do not expose guest forwarding keep the default.
    fn active_irq_is_guest_forwardable(_active: &Self::ActiveIrq) -> bool {
        false
    }

    fn acknowledge_ipi(active: &mut Self::ActiveIrq);

    fn systick_irq() -> IrqId;

    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError> {
        match source {
            IrqSource::ControllerLine { domain, hwirq } => Ok(IrqId::new(domain, hwirq)),
            IrqSource::AcpiGsi(_) | IrqSource::AcpiGsiRoute(_) => Err(IrqError::Unsupported),
        }
    }

    fn secondary_init();

    /// Freezes and publishes architecture boot IRQ topology before any
    /// CPU-local interrupt source is enabled.
    ///
    /// Architectures whose controller publication already happens during probe
    /// keep the default no-op.
    fn finalize_boot_irq_topology(_cpu_idx: usize) -> Result<(), IrqError> {
        Ok(())
    }

    fn init_boot_irq_cpu(cpu_idx: usize, role: crate::irq::CpuBootRole) -> Result<(), IrqError>;

    fn send_ipi_to_cpu(cpu_id: usize) -> Result<(), IrqError> {
        let _ = cpu_id;
        Err(IrqError::Unsupported)
    }
}

#[allow(dead_code)]
pub fn ioremap(addr: u64, size: usize) -> anyhow::Result<MmioRaw> {
    let addr = usize::try_from(addr).map_err(|_| {
        IoremapError::from(PagingError::address_overflow(
            "MMIO physical address exceeds PhysAddr",
        ))
    })?;
    addr.checked_add(size).ok_or_else(|| {
        IoremapError::from(PagingError::address_overflow(
            "MMIO physical range overflows",
        ))
    })?;
    let paddr = <someboot::arch::Arch as ArchTrait>::canonicalize_paddr(addr);
    paddr.checked_add(size).ok_or_else(|| {
        IoremapError::from(PagingError::address_overflow(
            "canonical MMIO physical range overflows",
        ))
    })?;
    let mmio = unsafe { mmio_api::ioremap_raw((paddr as u64).into(), size)? };
    Ok(mmio)
}

/// Maps an MMIO window whose lease is owned by the returned value.
///
/// Callers keep the `Mmio` alive for as long as any derived register access
/// capability exists, so the mapping is released on drop only when the last
/// user is gone.
#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub fn ioremap_owned(addr: u64, size: usize) -> anyhow::Result<mmio_api::Mmio> {
    let addr = usize::try_from(addr).map_err(|_| {
        IoremapError::from(PagingError::address_overflow(
            "MMIO physical address exceeds PhysAddr",
        ))
    })?;
    addr.checked_add(size).ok_or_else(|| {
        IoremapError::from(PagingError::address_overflow(
            "MMIO physical range overflows",
        ))
    })?;
    let paddr = <someboot::arch::Arch as ArchTrait>::canonicalize_paddr(addr);
    paddr.checked_add(size).ok_or_else(|| {
        IoremapError::from(PagingError::address_overflow(
            "canonical MMIO physical range overflows",
        ))
    })?;
    Ok(mmio_api::ioremap((paddr as u64).into(), size)?)
}

#[derive(thiserror::Error, Debug)]
#[error(transparent)]
pub struct IoremapError(#[from] PagingError);

impl From<IoremapError> for OnProbeError {
    fn from(value: IoremapError) -> Self {
        OnProbeError::Other(format!("ioremap error: {value}").into())
    }
}
