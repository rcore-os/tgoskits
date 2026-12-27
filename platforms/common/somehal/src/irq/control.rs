//! Device control. Never hold the domain registry across an rdrive call.
use rdif_intc::Intc;
use rdrive::DeviceId;

use super::{CpuMask, IrqAffinity, IrqDomainId, IrqError, IrqId, domain};
use crate::{arch::Plat, common::PlatOp};

/// Enables or disables `irq` directly through its owning interrupt controller.
///
/// Returns [`IrqError::Busy`] if the controller lock is already held.
pub fn set_controller_irq_enabled(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
    with_intc_by_domain(irq.domain, |intc| intc.set_enabled(irq, enabled))
}

/// Routes one controller-owned IRQ through its registered controller capability.
///
/// Controllers whose target encoding depends on platform CPU identity tables
/// report `Unsupported` here; the platform adapter performs that routing in its
/// architecture backend instead of downcasting inside a shared helper.
pub fn set_controller_irq_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
    with_intc_by_domain(irq.domain, |intc| intc.set_affinity(irq, affinity))
}

/// Validates one controller-owned IRQ without accessing registers.
pub fn validate_controller_irq(irq: IrqId) -> Result<(), IrqError> {
    with_intc_by_domain(irq.domain, |intc| intc.validate_irq(irq))
}

/// Returns the interrupt controller registered for `domain`.
///
/// The controller is validated against the domain identity before the handle
/// is returned, so a stale owner mapping cannot silently operate another
/// controller.
pub fn intc_by_domain(domain: IrqDomainId) -> Result<rdrive::Device<Intc>, IrqError> {
    let device = lookup_intc(domain)?;
    with_checked_intc(&device, domain, |_| Ok(()))?;
    Ok(device)
}

fn lookup_intc(domain: IrqDomainId) -> Result<rdrive::Device<Intc>, IrqError> {
    let owner = domain::owner(domain)?;
    rdrive::get::<Intc>(owner).map_err(|_| IrqError::Unsupported)
}

// Validate the identity and run the operation under the same device lock.
fn with_checked_intc<R>(
    device: &rdrive::Device<Intc>,
    domain: IrqDomainId,
    f: impl FnOnce(&mut Intc) -> Result<R, IrqError>,
) -> Result<R, IrqError> {
    let mut intc = device.try_lock().map_err(|_| IrqError::Busy)?;
    if intc.domain() != domain {
        return Err(IrqError::Controller);
    }
    f(&mut intc)
}

/// The callback must not reacquire the same controller.
pub(crate) fn with_intc_by_domain<R>(
    domain: IrqDomainId,
    f: impl FnOnce(&mut Intc) -> Result<R, IrqError>,
) -> Result<R, IrqError> {
    let device = lookup_intc(domain)?;
    with_checked_intc(&device, domain, f)
}

/// Resolves an interrupt specifier against its firmware-selected controller.
pub fn irq_setup_by_fdt(irq_parent: DeviceId, irq_cell: &[u32]) -> Result<IrqId, IrqError> {
    let device = rdrive::get::<Intc>(irq_parent).map_err(|_| IrqError::Unsupported)?;
    let id = device.try_lock().map_err(|_| IrqError::Busy)?.domain();
    if domain::owner(id)? != irq_parent {
        return Err(IrqError::InvalidIrq);
    }
    with_checked_intc(&device, id, |intc| {
        let translation = intc.translate_fdt(irq_cell)?;
        intc.configure(&translation)?;
        Ok(translation.id)
    })
}

/// Enables or disables `irq`, applying the operation to its parent hardware
/// line when `irq` is a routed leaf.
pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError> {
    debug!("Setting IRQ {:?} enable to {}", irq, enable);
    Plat::irq_set_enable(irq, enable)
}

/// Reads the single-CPU targets supported by the owning hardware. The
/// registry applies runtime admission, online and housekeeping constraints.
pub fn reachable_cpus(irq: IrqId) -> Result<CpuMask, IrqError> {
    Plat::reachable_cpus(irq)
}

/// Sets the hardware affinity of `irq`, applying it to the parent hardware line
/// when `irq` is a routed leaf.
pub fn irq_set_affinity(irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
    Plat::irq_set_affinity(irq, affinity)
}
