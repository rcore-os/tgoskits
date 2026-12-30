//! One-to-one dispatch routes. Cascaded interrupt demultiplexers stay in
//! their controllers. A route never changes the hardware completion token.
#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
use super::IrqError;
use super::IrqId;
use crate::{arch::Plat, common::PlatOp};

#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
mod dynamic;
#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) use dynamic::{DynamicRoutes, RouteOwner};

pub(crate) struct ResolvedIrq {
    pub(crate) id: IrqId,
    // The writer retains the final reference until after dispatch and EOI.
    #[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
    _reader: Option<alloc::sync::Arc<()>>,
}

impl ResolvedIrq {
    pub(crate) fn direct(id: IrqId) -> Self {
        Self {
            id,
            #[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
            _reader: None,
        }
    }
}

/// Returns a snapshot of the dispatch identity. Only an active claim pins a
/// route across handler execution. A closed route is unavailable for dispatch.
pub fn resolve_irq_route(physical: IrqId) -> IrqId {
    Plat::resolve_active_irq(physical).map_or(physical, |route| route.id)
}

/// Looks up the physical endpoint of a logical interrupt on the control path.
pub fn parent_irq_for_leaf(logical: IrqId) -> Option<IrqId> {
    cfg_select! {
        any(target_arch = "aarch64", target_arch = "x86_64") => {
            super::domain::routes(logical.domain)?
                .parent(logical)
                .ok()
                .flatten()
        }
        target_arch = "loongarch64" => crate::arch::parent_irq_for_leaf(logical),
        _ => {
            let _ = logical;
            None
        }
    }
}

// PCH-PIC needs both halves of a cascade transition, so only MSI controllers
// translate the leaf before programming their physical interrupt.
#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) fn with_control_target<T>(
    irq: IrqId,
    operation: impl FnOnce(IrqId) -> Result<T, IrqError>,
) -> Result<T, IrqError> {
    let Some(routes) = super::domain::routes(irq.domain) else {
        return operation(irq);
    };
    let Some(physical) = routes.parent(irq)? else {
        return operation(irq);
    };
    // Recheck the forward edge after dropping the reverse lock. Pin it for
    // the whole operation so vector reuse cannot redirect a stale request.
    let parent = super::domain::routes(physical.domain).ok_or(IrqError::InvalidIrq)?;
    let current = parent.resolve(physical).ok_or(IrqError::Busy)?;
    if current.id != irq {
        return Err(IrqError::InvalidIrq);
    }
    operation(physical)
}

#[cfg(any(test, target_arch = "loongarch64"))]
mod fixed;
#[cfg(target_arch = "loongarch64")]
pub(crate) use fixed::FixedRoutes;
