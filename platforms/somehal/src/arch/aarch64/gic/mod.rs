use arm_gic_driver::fdt_parse_irq_config;
use irq_framework::{IrqDomainId, IrqId};
use rdif_intc::{Intc, Interface};
use rdrive::Device;

mod its;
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

pub fn init_current_cpu() {
    let cpu_idx = crate::cpu::current_cpu_idx()
        .unwrap_or_else(|| panic!("current logical CPU index is not available for GIC init"));
    init_cpu(cpu_idx);
}

pub fn init_cpu(cpu_idx: usize) {
    match backend() {
        GicBackend::V2 => v2::init_cpu(cpu_idx),
        GicBackend::V3 => v3::init_cpu(cpu_idx),
        GicBackend::None => {
            if v3::is_support_icc() {
                v3::init_cpu(cpu_idx);
            } else {
                v2::init_cpu(cpu_idx);
            }
        }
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

fn get_primary_gicd() -> Result<Device<Intc>, crate::irq::IrqError> {
    let domain = published_domain().ok_or(crate::irq::IrqError::Unsupported)?;
    crate::irq::intc_by_domain(domain)
}

pub fn with_gic_domain<T: Interface, R>(
    domain: IrqDomainId,
    f: impl FnOnce(&mut T) -> R,
) -> Result<R, crate::irq::IrqError> {
    let mut intc = crate::irq::intc_by_domain(domain)?
        .try_lock()
        .map_err(|_| crate::irq::IrqError::Busy)?;
    let gic = intc
        .typed_mut::<T>()
        .ok_or(crate::irq::IrqError::Unsupported)?;
    Ok(f(gic))
}

pub fn with_primary_gic<T: Interface, R>(
    f: impl FnOnce(&mut T) -> R,
) -> Result<R, crate::irq::IrqError> {
    let mut intc = get_primary_gicd()?
        .try_lock()
        .map_err(|_| crate::irq::IrqError::Busy)?;
    let gic = intc
        .typed_mut::<T>()
        .ok_or(crate::irq::IrqError::Unsupported)?;
    Ok(f(gic))
}

pub fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), crate::irq::IrqError> {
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

pub fn irq_set_trigger(
    irq: IrqId,
    trigger: crate::irq::IrqTrigger,
) -> Result<(), crate::irq::IrqError> {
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

pub fn irq_set_affinity(
    irq: IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), crate::irq::IrqError> {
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

pub fn setup_irq_by_fdt(cells: &[u32]) -> Result<rdif_intc::IrqTranslation, crate::irq::IrqError> {
    fdt_parse_irq_config(cells).map_err(|_| crate::irq::IrqError::InvalidIrq)?;
    let mut gic = rdrive::get_one::<Intc>()
        .ok_or(crate::irq::IrqError::Unsupported)?
        .lock()
        .map_err(|_| crate::irq::IrqError::Controller)?;
    let translation = gic.translate_fdt(cells)?;
    gic.configure(&translation)?;
    Ok(translation)
}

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

pub enum ActiveIrq {
    V2(v2::ActiveIrq),
    V3(v3::ActiveIrq),
}

impl ActiveIrq {
    pub fn id(&self) -> rdrive::IrqId {
        match self {
            Self::V2(active) => active.id(),
            Self::V3(active) => active.id(),
        }
    }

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
