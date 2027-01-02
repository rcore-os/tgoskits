//! Hosted RISC-V controller queries. The regular platform still owns CPU
//! context and the registry. Only the simulated controller knows its lines.

pub(super) use ax_plat::irq::{set_affinity, set_enable, validate_percpu};

use super::{CpuId, CpuMask, IrqError, IrqId, IrqLineState, IrqOps, OnceLock};

/// Hardware observations needed for an exclusive global reservation.
pub trait Controller: Sync {
    /// Reports addressable CPUs, including any previous receiver.
    fn reachable_cpus(&self, irq: IrqId) -> Result<CpuMask, IrqError>;
    /// Reads the route and enable bit before control changes hands.
    fn global_state(&self, irq: IrqId) -> Result<IrqLineState, IrqError>;
    /// Fences previously acknowledged deliveries on the given CPU.
    fn synchronize_entry(&self, irq: IrqId, cpu: CpuId) -> Result<(), IrqError>;
}

static CONTROLLER: OnceLock<&'static dyn Controller> = OnceLock::new();

/// Installs the hosted platform's process-wide controller once.
pub fn install(controller: &'static dyn Controller) {
    CONTROLLER.call_once(|| controller);
}

pub(super) fn reachable_cpus(irq: IrqId) -> Result<CpuMask, IrqError> {
    match CONTROLLER.get() {
        Some(controller) => controller.reachable_cpus(irq),
        None => ax_plat::irq::reachable_cpus(irq),
    }
}

pub(super) fn global_state(irq: IrqId) -> Result<IrqLineState, IrqError> {
    match CONTROLLER.get() {
        Some(controller) => controller.global_state(irq),
        None => ax_plat::irq::global_state(irq),
    }
}

pub(super) fn synchronize_entry(irq: IrqId, cpu: CpuId) -> Result<(), IrqError> {
    match CONTROLLER.get() {
        Some(controller) => controller.synchronize_entry(irq, cpu),
        None => super::PlatIrqOps.run_on_cpu_sync(cpu, |_| {}, core::ptr::null_mut()),
    }
}
