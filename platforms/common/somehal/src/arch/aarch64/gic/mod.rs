//! Arm Generic Interrupt Controller management for AArch64.

use irq_framework::{CpuId, CpuMask, IrqDomainId, IrqError, IrqId};
use rdif_intc::Interface;

mod its;

pub(super) fn resolve_active_irq(physical: IrqId) -> Option<crate::irq::route::ResolvedIrq> {
    if physical.hwirq.0 >= its::LPI_INTID_BASE
        && let Some(routes) = its::LPI_ROUTES.get()
    {
        return routes.resolve(physical);
    }
    Some(crate::irq::route::ResolvedIrq::direct(physical))
}
mod trigger;
mod v2;
mod v3;

use core::sync::atomic::{AtomicU8, AtomicU16, Ordering};

const UNPUBLISHED_DOMAIN: u16 = u16::MAX;

#[derive(Clone, Copy, Eq, PartialEq)]
enum GicBackend {
    None = 0,
    V2   = 2,
    V3   = 3,
}

static GIC_BACKEND: AtomicU8 = AtomicU8::new(GicBackend::None as u8);
// The single boot GIC identity, published once the controller is registered.
// Hard-IRQ dispatch reads this endpoint identity instead of the domain registry.
static GIC_DOMAIN: AtomicU16 = AtomicU16::new(UNPUBLISHED_DOMAIN);

fn set_backend(backend: GicBackend) {
    GIC_BACKEND.store(backend as u8, Ordering::Release);
}

fn backend() -> GicBackend {
    match GIC_BACKEND.load(Ordering::Acquire) {
        2 => GicBackend::V2,
        3 => GicBackend::V3,
        _ => GicBackend::None,
    }
}

/// Checks whether a new kernel can take over the interrupt controller without
/// inheriting a live reference to the old kernel's memory. Call after probe on
/// the only running CPU, with no further ITS initialization allowed.
pub fn check_handoff() -> Result<(), &'static str> {
    match backend() {
        GicBackend::None => Err("missing GIC at handoff"),
        GicBackend::V2 => Ok(()),
        GicBackend::V3 => with_primary_gic::<arm_gic_driver::v3::Gic, _>(|gic| {
            if !gic.system_register_access_enabled() {
                return Err("GICv3 system register access is disabled");
            }
            if gic.lpis_enabled() {
                return Err("GICv3 LPIs still active; boot the loader with irqchip.gicv3_nolpi=1");
            }
            Ok(())
        })
        .map_err(|_| "cannot inspect primary GICv3 before handoff")?,
    }
}

/// Initializes the GIC interface for the calling logical CPU.
///
/// Panics if the current logical CPU index is unavailable.
pub fn init_current_cpu() -> Result<(), crate::irq::IrqError> {
    let cpu_idx = crate::cpu::current_cpu_idx()
        .unwrap_or_else(|| panic!("current logical CPU index is not available for GIC init"));
    init_cpu(cpu_idx)
}

/// Initializes per-CPU GIC state for the given logical CPU.
pub fn init_cpu(cpu_idx: usize) -> Result<(), crate::irq::IrqError> {
    match backend() {
        GicBackend::V2 => {
            v2::init_cpu(cpu_idx);
            Ok(())
        }
        GicBackend::V3 => v3::init_cpu(cpu_idx),
        GicBackend::None => Err(crate::irq::IrqError::Controller),
    }
}

pub(super) fn publish_domain(domain: IrqDomainId) -> Result<(), IrqDomainId> {
    match GIC_DOMAIN.compare_exchange(
        UNPUBLISHED_DOMAIN,
        domain.0,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => Ok(()),
        Err(existing) if existing == domain.0 => Ok(()),
        Err(existing) => Err(IrqDomainId(existing)),
    }
}

pub(crate) fn published_domain() -> Option<IrqDomainId> {
    match GIC_DOMAIN.load(Ordering::Acquire) {
        UNPUBLISHED_DOMAIN => None,
        id => Some(IrqDomainId(id)),
    }
}

pub(crate) fn owns_domain(domain: IrqDomainId) -> bool {
    published_domain() == Some(domain)
}

/// Runs `f` with the typed GIC controller for `domain`.
///
/// Returns [`crate::irq::IrqError::Busy`] if the controller lock is held,
/// [`crate::irq::IrqError::Unsupported`] if `domain` is not a GIC controller
/// of type `T`, or the lookup error if no controller is registered.
pub fn with_gic_domain<T: Interface, R>(
    domain: IrqDomainId,
    f: impl FnOnce(&mut T) -> R,
) -> Result<R, crate::irq::IrqError> {
    crate::irq::with_intc_by_domain(domain, |intc| {
        let gic = intc
            .typed_mut::<T>()
            .ok_or(crate::irq::IrqError::Unsupported)?;
        Ok(f(gic))
    })
}

/// Runs `f` with the primary GIC controller.
pub fn with_primary_gic<T: Interface, R>(
    f: impl FnOnce(&mut T) -> R,
) -> Result<R, crate::irq::IrqError> {
    let domain = published_domain().ok_or(crate::irq::IrqError::Unsupported)?;
    with_gic_domain(domain, f)
}

pub(super) fn validate_line(irq: IrqId) -> Result<(), crate::irq::IrqError> {
    if irq.hwirq.0 >= its::LPI_INTID_BASE {
        return its::validate_lpi(irq);
    }
    crate::irq::validate_controller_irq(irq)
}

fn with_gic_line<T: Interface, R>(
    irq: IrqId,
    operation: impl FnOnce(&mut T) -> Result<R, crate::irq::IrqError>,
) -> Result<R, crate::irq::IrqError> {
    crate::irq::with_intc_by_domain(irq.domain, |intc| {
        intc.validate_irq(irq)?;
        operation(
            intc.typed_mut::<T>()
                .ok_or(crate::irq::IrqError::Unsupported)?,
        )
    })
}

/// Enables or disables `irq` in the active GIC backend.
pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), crate::irq::IrqError> {
    if !owns_domain(irq.domain) {
        return Err(crate::irq::IrqError::InvalidIrq);
    }
    let result = match backend() {
        GicBackend::V2 => v2::irq_set_enable(irq, enable),
        GicBackend::V3 => v3::irq_set_enable(irq, enable),
        GicBackend::None => Err(crate::irq::IrqError::Unsupported),
    };
    if result.is_ok() {
        controller_sync_barrier();
    }
    result
}

/// Configures `irq` as edge- or level-triggered in the active GIC backend.
pub fn irq_set_trigger(
    irq: IrqId,
    trigger: crate::irq::IrqTrigger,
) -> Result<(), crate::irq::IrqError> {
    if !owns_domain(irq.domain) {
        return Err(crate::irq::IrqError::InvalidIrq);
    }
    let trigger = match trigger {
        crate::irq::IrqTrigger::Edge => arm_gic_driver::v3::Trigger::Edge,
        crate::irq::IrqTrigger::Level => arm_gic_driver::v3::Trigger::Level,
    };
    let result = match backend() {
        GicBackend::V2 => v2::irq_set_trigger(irq, trigger),
        GicBackend::V3 => v3::irq_set_trigger(irq, trigger),
        GicBackend::None => Err(crate::irq::IrqError::Unsupported),
    };
    if result.is_ok() {
        controller_sync_barrier();
    }
    result
}

pub(super) fn reachable_cpus(irq: IrqId) -> Result<CpuMask, IrqError> {
    if !owns_domain(irq.domain) {
        return Err(IrqError::InvalidIrq);
    }
    match irq.hwirq.0 {
        0..32 => Err(IrqError::Unsupported),
        32..1020 => match backend() {
            GicBackend::V2 => {
                crate::irq::validate_controller_irq(irq)?;
                CpuMask::try_from_cpus(
                    (0..someboot::smp::cpu_count())
                        .filter(|&cpu| v2::cpu_target(cpu).is_some())
                        .map(CpuId),
                )
            }
            GicBackend::V3 => v3::spi_targets(irq),
            GicBackend::None => Err(IrqError::Unsupported),
        },
        its::LPI_INTID_BASE.. => its::lpi_targets(irq),
        _ => Err(IrqError::InvalidIrq),
    }
}

pub(super) fn global_state(irq: IrqId) -> Result<crate::irq::IrqLineState, IrqError> {
    if !owns_domain(irq.domain) {
        return Err(IrqError::InvalidIrq);
    }
    match irq.hwirq.0 {
        0..32 => Err(IrqError::Unsupported),
        32..1020 => match backend() {
            GicBackend::V2 => v2::spi_state(irq),
            GicBackend::V3 => v3::spi_state(irq),
            GicBackend::None => Err(IrqError::Unsupported),
        },
        its::LPI_INTID_BASE.. => its::lpi_state(irq),
        _ => Err(IrqError::InvalidIrq),
    }
}

/// Sets the CPU affinity of `irq` in the active GIC backend.
pub fn irq_set_affinity(
    irq: IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), crate::irq::IrqError> {
    if !owns_domain(irq.domain) {
        return Err(crate::irq::IrqError::InvalidIrq);
    }
    match backend() {
        GicBackend::V2 => v2::irq_set_affinity(irq, affinity),
        GicBackend::V3 => v3::irq_set_affinity(irq, affinity),
        GicBackend::None => {
            if v3::is_support_icc() {
                v3::irq_set_affinity(irq, affinity)
            } else {
                v2::irq_set_affinity(irq, affinity)
            }
        }
    }
}

/// Translates and configures an IRQ described by FDT interrupt-specifier
/// cells through the primary GIC.
pub fn setup_irq_by_fdt(cells: &[u32]) -> Result<rdif_intc::IrqTranslation, crate::irq::IrqError> {
    let domain = published_domain().ok_or(crate::irq::IrqError::Unsupported)?;
    crate::irq::with_intc_by_domain(domain, |intc| {
        let translation = intc.translate_fdt(cells)?;
        intc.configure(&translation)?;
        Ok(translation)
    })
}

/// Sends an inter-processor interrupt through the active GIC backend.
pub fn send_ipi(
    irq: rdrive::IrqId,
    target: crate::irq::IpiTarget,
) -> Result<(), crate::irq::IrqError> {
    let raw = irq.into();
    match backend() {
        GicBackend::V2 => v2::send_ipi(raw, target),
        GicBackend::V3 => v3::send_ipi(raw, target),
        GicBackend::None => {
            if v3::is_support_icc() {
                v3::send_ipi(raw, target)
            } else {
                v2::send_ipi(raw, target)
            }
        }
    }
}

fn controller_sync_barrier() {
    // Complete prior GIC writes before subsequent local interrupt delivery.
    ax_cpu::barrier::data_sync_system();
    ax_cpu::barrier::instruction_sync();
}

fn hardware_cpu_id(cpu_idx: usize) -> Result<usize, crate::irq::IrqError> {
    someboot::smp::cpu_idx_to_id(cpu_idx).ok_or(crate::irq::IrqError::InvalidCpu)
}

/// An acknowledged GIC interrupt awaiting priority drop and EOI.
pub enum ActiveIrq {
    /// Active interrupt state owned by the GICv2 backend.
    V2(
        /// Backend-specific acknowledged GICv2 interrupt state.
        v2::ActiveIrq,
    ),
    /// Active interrupt state owned by the GICv3 backend.
    V3(
        /// Backend-specific acknowledged GICv3 interrupt state.
        v3::ActiveIrq,
    ),
}

impl ActiveIrq {
    /// Returns the raw GIC interrupt identifier.
    pub fn id(&self) -> rdrive::IrqId {
        match self {
            Self::V2(active) => active.id(),
            Self::V3(active) => active.id(),
        }
    }

    /// Completes an IPI's priority drop or EOI so another SGI can become
    /// immediately visible.
    pub fn acknowledge_ipi(&mut self) {
        match self {
            Self::V2(active) => active.acknowledge_ipi(),
            Self::V3(active) => active.acknowledge_ipi(),
        }
        // Linux completes the GIC priority drop before entering the logical
        // IPI handler so a new SGI can become observable immediately.
        ax_cpu::barrier::instruction_sync();
    }
}

/// Claims the highest-priority pending GIC interrupt for the calling CPU.
///
/// Returns `None` when no interrupt is pending.
pub fn begin_irq() -> Option<ActiveIrq> {
    match backend() {
        GicBackend::V2 => v2::begin_irq().map(ActiveIrq::V2),
        GicBackend::V3 => v3::begin_irq().map(ActiveIrq::V3),
        GicBackend::None => {
            if v3::is_support_icc() {
                v3::begin_irq().map(ActiveIrq::V3)
            } else {
                v2::begin_irq().map(ActiveIrq::V2)
            }
        }
    }
}
