//! VM-local delivery of physical PLIC and APLIC claims. Hardware and route ownership
//! stay separate so a failed drain never advertises a free host source.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    vec::Vec,
};

use ax_irq::{
    CpuId, IrqError,
    riscv64_hv::{GuestIrqLease, GuestIrqUse, IrqTranslation, resolve_guest_external_irq},
};
use riscv_vplic::{PLIC_NUM_SOURCES, VPlicGlobal};

use super::RunKickBinding;
use crate::{
    AxVmError, AxVmResult, config::PassthroughInterrupt, host::task::IrqNotification,
    sync::MutexExt,
};

mod delivery;
mod routes;

#[cfg(all(test, feature = "host-test"))]
mod tests;
#[cfg(not(all(test, feature = "host-test")))]
mod worker;

pub(super) use routes::publish_physical_claim_from_irq;
use routes::route;
#[cfg(all(test, feature = "host-test"))]
use tests::Worker;
#[cfg(not(all(test, feature = "host-test")))]
use worker::Worker;

pub(super) struct PhysicalIrqBridge {
    guest: Arc<Guest>,
    lifecycle: Mutex<Lifecycle>,
}

struct Guest {
    vm_id: usize,
    vplic: Arc<VPlicGlobal>,
    kick: Arc<RunKickBinding>,
    vcpu_count: usize,
    irqs: Arc<[IrqTranslation]>,
    usage: GuestIrqUse,
    target: CpuId,
}

enum Lifecycle {
    Stopped,
    Changing,
    Running(Run),
    Retained(Run),
}

impl PhysicalIrqBridge {
    pub(super) fn new(
        vm_id: usize,
        vplic: Arc<VPlicGlobal>,
        kick: Arc<RunKickBinding>,
        vcpu_count: usize,
        mappings: Mappings,
        target_cpu: usize,
    ) -> Self {
        let guest = Arc::new(Guest {
            vm_id,
            vplic,
            kick,
            vcpu_count,
            irqs: mappings.routes,
            usage: mappings.usage,
            target: CpuId(target_cpu),
        });
        Self {
            guest,
            lifecycle: Mutex::new(Lifecycle::Stopped),
        }
    }

    pub(super) fn owns_source(&self, source: usize) -> bool {
        self.guest
            .irqs
            .iter()
            .any(|irq| irq.id.hwirq.0 as usize == source)
    }

    pub(super) fn start(&self) -> AxVmResult {
        if self.guest.irqs.is_empty() {
            return Ok(());
        }
        {
            let mut state = self.lifecycle.lock_unpoisoned();
            match *state {
                Lifecycle::Stopped => *state = Lifecycle::Changing,
                Lifecycle::Running(_) => return Ok(()),
                _ => return Err(busy("previous transition has not retired")),
            }
        }

        let mut run = Run::new(self.guest.clone());
        match run.start() {
            Ok(()) => {
                *self.lifecycle.lock_unpoisoned() = Lifecycle::Running(run);
                Ok(())
            }
            Err(cause) => match self.retire(run) {
                Ok(()) => Err(cause),
                Err(rollback) => Err(AxVmError::lifecycle_rollback(
                    "start RISC-V physical IRQ bridge",
                    cause,
                    rollback,
                )),
            },
        }
    }

    pub(super) fn stop(&self) -> AxVmResult {
        let run = {
            let mut state = self.lifecycle.lock_unpoisoned();
            if matches!(*state, Lifecycle::Stopped) {
                return Ok(());
            }
            match core::mem::replace(&mut *state, Lifecycle::Changing) {
                Lifecycle::Running(run) | Lifecycle::Retained(run) => run,
                _ => return Err(busy("concurrent start or stop")),
            }
        };
        self.retire(run)
    }

    fn retire(&self, mut run: Run) -> AxVmResult {
        // No lifecycle lock is held across controller calls, waits or joins.
        let result = run.stop();
        *self.lifecycle.lock_unpoisoned() = if result.is_ok() {
            Lifecycle::Stopped
        } else {
            Lifecycle::Retained(run)
        };
        result
    }

    /// Called only for a vPLIC transition from active to completed.
    pub(super) fn complete_source(&self, source: usize) -> AxVmResult {
        if self.owns_source(source) {
            route(source).guest_eoi(&self.guest)?;
        }
        Ok(())
    }
}

impl Drop for PhysicalIrqBridge {
    fn drop(&mut self) {
        // The runtime attempted normal shutdown first. If that failed, the
        // worker, completion tokens and leases must survive until reset.
        let state = self.lifecycle.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Lifecycle::Retained(run) = core::mem::replace(state, Lifecycle::Stopped) {
            core::mem::forget(run);
        }
    }
}

/// Immutable machine plan. Physical trigger and lifetime come from the
/// host assignment. Only the source number crosses the virtual PLIC ABI.
#[derive(Clone)]
pub(super) struct Mappings {
    routes: Arc<[IrqTranslation]>,
    usage: GuestIrqUse,
}

pub(super) fn resolve_mappings(
    sources: &[PassthroughInterrupt],
    usage: GuestIrqUse,
) -> AxVmResult<Mappings> {
    let mut routes: Vec<IrqTranslation> = Vec::with_capacity(sources.len());
    for mapping in sources {
        let source = mapping.source;
        if !(1..PLIC_NUM_SOURCES).contains(&(source as usize)) {
            return Err(AxVmError::invalid_input("map vPLIC source", source));
        }
        let id = resolve_guest_external_irq(mapping.host_controller, source)
            .map_err(|error| host_error("resolve host external IRQ", error))?;
        if id.hwirq.0 != source
            || routes
                .first()
                .is_some_and(|first| first.id.domain != id.domain)
        {
            return Err(AxVmError::unsupported(
                "map physical IRQ",
                "one identity-mapped host domain required",
            ));
        }
        if routes.iter().any(|route| route.id == id) {
            return Err(busy("duplicate physical IRQ mapping"));
        }
        routes.push(IrqTranslation {
            id,
            trigger: mapping.controller_trigger,
        });
    }
    Ok(Mappings {
        routes: routes.into(),
        usage,
    })
}

/// One notification can be consumed only by the worker that first waited on it.
struct RunInputs {
    guest: Arc<Guest>,
    notify: IrqNotification,
    accepting: AtomicBool,
}

impl RunInputs {
    fn inject_pending(self: &Arc<Self>) {
        for irq in self.guest.irqs.iter() {
            let source = irq.id.hwirq.0 as usize;
            if let Err(error) = route(source).inject(self, || self.guest.inject(source)) {
                warn!(
                    "VM[{}] physical IRQ {irq:?} delivery failed: {error}",
                    self.guest.vm_id
                );
            }
        }
    }
}

impl Guest {
    fn inject(&self, source: usize) -> AxVmResult {
        // One host gateway request authorizes exactly one guest claim, for
        // both edge and level devices. The physical gateway re-samples a
        // still asserted level after host completion. Re-pending it in the
        // vPLIC as well would let a guest claim the same request twice.
        self.vplic
            .set_pending(source)
            .map_err(|e| AxVmError::interrupt("inject physical IRQ", e))?;
        for vcpu in 0..self.vcpu_count {
            if let Err(error) = self.kick.kick(vcpu) {
                trace!(
                    "VM[{}] physical IRQ could not wake vCPU {vcpu}: {error:?}",
                    self.vm_id
                );
            }
        }
        Ok(())
    }
}

struct Run {
    inputs: Arc<RunInputs>,
    leases: Vec<GuestIrqLease>,
    installed: usize,
    worker: Option<Worker>,
}

impl Run {
    fn new(guest: Arc<Guest>) -> Self {
        Self {
            leases: Vec::with_capacity(guest.irqs.len()),
            inputs: Arc::new(RunInputs {
                guest,
                notify: IrqNotification::new(),
                accepting: AtomicBool::new(false),
            }),
            installed: 0,
            worker: None,
        }
    }

    fn start(&mut self) -> AxVmResult {
        let guest = &self.inputs.guest;
        for &irq in guest.irqs.iter() {
            let lease = GuestIrqLease::acquire(irq, guest.target, guest.usage)
                .map_err(|e| host_error("lease physical IRQ", e))?;
            self.leases.push(lease);
        }
        for lease in &self.leases {
            let binding = lease.binding().expect("a fresh lease owns a claim slot");
            route(binding.irq().hwirq.0 as usize).install(binding, &self.inputs)?;
            self.installed += 1;
        }
        self.worker = Some(Worker::start(self.inputs.clone())?);
        self.inputs.accepting.store(true, Ordering::Release);
        GuestIrqLease::activate(&mut self.leases)
            .map_err(|e| host_error("activate physical IRQs", e))
    }

    fn stop(&mut self) -> AxVmResult {
        self.inputs.accepting.store(false, Ordering::Release);
        self.quiesce()?;
        let guest = &self.inputs.guest;
        let installed = &guest.irqs[..self.installed];
        for irq in installed {
            route(irq.id.hwirq.0 as usize).check_quiet(&self.inputs)?;
        }
        if let Some(worker) = &mut self.worker {
            worker.stop(&self.inputs)?;
            self.worker = None;
        }
        for irq in installed {
            route(irq.id.hwirq.0 as usize).drain(&self.inputs)?;
        }
        for irq in installed {
            guest
                .vplic
                .reset_input(irq.id.hwirq.0 as usize)
                .map_err(|e| AxVmError::interrupt("clear physical vPLIC input", e))?;
        }
        for irq in installed.iter().rev() {
            route(irq.id.hwirq.0 as usize).remove(&self.inputs)?;
            self.installed -= 1;
        }
        while let Some(lease) = self.leases.last_mut() {
            lease
                .release()
                .map_err(|e| host_error("release physical IRQ", e))?;
            self.leases.pop();
        }
        Ok(())
    }

    fn quiesce(&mut self) -> AxVmResult {
        let active = &mut self.leases;
        let mut failure = None;
        for lease in active.iter_mut().rev() {
            if let Err(error) = lease.mask() {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(host_error("mask physical IRQ", error));
        }
        for lease in active.iter_mut().rev() {
            lease
                .synchronize()
                .map_err(|e| host_error("synchronize physical IRQ", e))?;
        }
        Ok(())
    }
}

fn busy(detail: &'static str) -> AxVmError {
    AxVmError::resource_conflict("physical IRQ route", detail)
}

fn host_error(operation: &'static str, error: IrqError) -> AxVmError {
    match error {
        IrqError::Unsupported => AxVmError::unsupported(operation, error),
        IrqError::Busy => AxVmError::resource_conflict(operation, error),
        _ => AxVmError::interrupt(operation, error),
    }
}
