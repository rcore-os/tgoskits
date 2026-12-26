// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! RISC-V wired interrupt ingress and VM-local PLIC or AIA delivery.

use std::{
    boxed::Box,
    collections::BTreeMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    vec::Vec,
};

use ax_irq::riscv64_hv::{ExternalClaimToken, GuestIrqUse};
use ax_std::os::arceos::sync::RawSpinLock;
use ax_sync::Mutex;
use axdevice::*;
use axdevice_base::*;
use axvm_types::{GuestPhysAddr, InterruptTriggerMode};
use riscv_vplic::*;

use crate::{
    AxVmError, AxVmResult, ax_err, ax_err_type,
    irq::model::{
        InterruptControllerEndpoint, InterruptControllerOwner, InterruptSourceId, RunEpoch,
        SourceEvent,
    },
    services::{RunSignals, SignalError},
};

mod aia;
#[cfg(all(
    feature = "fault-injection",
    not(feature = "host-test"),
    not(feature = "aia-runtime-test")
))]
mod hardware_tests;
mod physical;

#[derive(Clone)]
enum Controller {
    Plic(Arc<VPlicGlobal>),
    Aia(Arc<aia::Aia>),
}

impl Controller {
    fn drive(&self, source: usize, level: Option<bool>) -> AxVmResult {
        match self {
            Self::Aia(aia) => {
                aia.line(source, level);
                Ok(())
            }
            Self::Plic(plic) => match level {
                Some(high) => plic.set_irq_line_level(source, high).map(|_| ()),
                None => plic.set_pending(source),
            }
            .map_err(|e| AxVmError::interrupt("drive RISC-V controller input", e)),
        }
    }

    #[cfg(test)]
    fn is_pending(&self, source: usize) -> VplicResult<bool> {
        match self {
            Self::Plic(p) => p.is_pending(source),
            Self::Aia(_) => unreachable!(),
        }
    }
}

/// Run-bound vCPU wake target captured for one execution period.
///
/// The controller publishes its pending state before calling this binding, so
/// the binding carries no interrupt identity and never looks up the VM. The
/// owner installs the run-bound target before IRQ input is enabled and clears
/// it only after input is quiesced.
pub(super) struct RunKickBinding {
    signals: RawSpinLock<Option<Arc<RunSignals>>>,
}

impl RunKickBinding {
    fn new() -> Self {
        Self {
            signals: RawSpinLock::new(None),
        }
    }

    fn bind(&self, signals: Arc<RunSignals>) {
        *self.signals.lock_irqsave() = Some(signals);
    }

    fn clear(&self) {
        *self.signals.lock_irqsave() = None;
    }

    /// Clones the published target without holding the raw guard across a wake.
    fn current(&self) -> Option<Arc<RunSignals>> {
        self.signals.lock_irqsave().as_ref().cloned()
    }

    /// Wakes one vCPU from task context after controller state is visible.
    fn kick(&self, vcpu_id: usize) -> Result<(), SignalError> {
        match self.current() {
            Some(signals) => signals.kick(vcpu_id),
            None => Err(SignalError::Closed),
        }
    }
}

/// Typed VM-local access to interrupt state and run-bound wake lifecycle.
pub(crate) struct RiscvIrqRuntimeKey;

impl ServiceKey for RiscvIrqRuntimeKey {
    type Service = RiscvIrqRuntime;

    const NAME: &'static str = "riscv-irq-runtime";
    const CARDINALITY: ServiceCardinality = ServiceCardinality::Single;
}

/// Fixed source-state ingress used while the shared controller cannot accept
/// a run-bound event.
///
/// Wired callbacks may run in hard-IRQ context during the stop/activate window,
/// so they cannot take the vPLIC's sleepable state mutex. Both edge and level
/// entries retain source state until a task owner drains them. A PLIC exposes a
/// pending bit per source, so repeated edge raises coalesce while the source is
/// pending instead of creating a finite software counter that can overflow.
struct RiscvIrqIngress {
    edge_pending: Box<[AtomicBool]>,
    level_state: Box<[AtomicBool]>,
    level_dirty: Box<[AtomicBool]>,
}

impl RiscvIrqIngress {
    fn new() -> Self {
        let mut edge_pending = Vec::with_capacity(PLIC_NUM_SOURCES);
        let mut level_state = Vec::with_capacity(PLIC_NUM_SOURCES);
        let mut level_dirty = Vec::with_capacity(PLIC_NUM_SOURCES);
        for _ in 0..PLIC_NUM_SOURCES {
            edge_pending.push(AtomicBool::new(false));
            level_state.push(AtomicBool::new(false));
            level_dirty.push(AtomicBool::new(false));
        }
        Self {
            edge_pending: edge_pending.into_boxed_slice(),
            level_state: level_state.into_boxed_slice(),
            level_dirty: level_dirty.into_boxed_slice(),
        }
    }

    fn record_edge(&self, source: usize) -> bool {
        let Some(pending) = self.edge_pending.get(source) else {
            return false;
        };
        pending.store(true, Ordering::Release);
        true
    }

    fn record_level(&self, source: usize, asserted: bool) -> bool {
        let (Some(state), Some(dirty)) =
            (self.level_state.get(source), self.level_dirty.get(source))
        else {
            return false;
        };
        state.store(asserted, Ordering::Release);
        dirty.store(true, Ordering::Release);
        true
    }

    fn clear(&self) {
        for pending in &*self.edge_pending {
            pending.store(false, Ordering::Release);
        }
        for dirty in &*self.level_dirty {
            dirty.store(false, Ordering::Release);
        }
        for state in &*self.level_state {
            state.store(false, Ordering::Release);
        }
    }

    fn drain(&self) -> Vec<(usize, bool, Option<bool>)> {
        let mut changes = Vec::new();
        for source in 1..self.edge_pending.len() {
            let edge_pending = self.edge_pending[source].swap(false, Ordering::AcqRel);
            let level = self.level_dirty[source]
                .swap(false, Ordering::AcqRel)
                .then(|| self.level_state[source].load(Ordering::Acquire));
            if edge_pending || level.is_some() {
                changes.push((source, edge_pending, level));
            }
        }
        changes
    }
}

/// VM-owned RISC-V interrupt-controller runtime.
///
/// Wired callbacks enqueue source changes. The task-side owner updates
/// either PLIC state or the APLIC domain before waking the target. Only
/// the PLIC backend can install a physical IRQ bridge.
pub(crate) struct RiscvIrqRuntime {
    controller: Controller,
    ingress: Arc<RiscvIrqIngress>,
    sink: Arc<RiscvWiredSink>,
    /// Task-side registration table. Hard IRQ paths use the fixed physical
    /// ingress and never acquire this sleepable mutex.
    inputs: Mutex<BTreeMap<usize, (InterruptTriggerMode, WiredIrqInput)>>,
    kick: Arc<RunKickBinding>,
    physical: Option<physical::PhysicalIrqBridge>,
    vcpu_count: usize,
    /// True only while the physical bridge is admitted to publish this run.
    run_active: AtomicBool,
    /// Distinguishes initial pre-run wiring from callbacks after a retired run.
    has_activated: AtomicBool,
}

impl RiscvIrqRuntime {
    fn new(
        vm_id: usize,
        vcpu_count: usize,
        controller: Controller,
        physical_irqs: physical::Mappings,
        physical_target_cpu: usize,
    ) -> AxVmResult<Arc<Self>> {
        if vcpu_count == 0 {
            return ax_err!(InvalidInput, "a RISC-V VM must contain at least one vCPU");
        }
        if vcpu_count > usize::BITS as usize {
            return ax_err!(
                Unsupported,
                std::format!(
                    "RISC-V VM has {vcpu_count} vCPUs, but the run-bound wake bitmap supports at \
                     most {}",
                    usize::BITS
                )
            );
        }
        let kick = Arc::new(RunKickBinding::new());
        let ingress = Arc::new(RiscvIrqIngress::new());
        let physical = match &controller {
            Controller::Aia(_) => None,
            Controller::Plic(vplic) => Some(physical::PhysicalIrqBridge::new(
                vm_id,
                vplic.clone(),
                kick.clone(),
                vcpu_count,
                physical_irqs,
                physical_target_cpu,
            )),
        };
        Ok(Arc::new_cyclic(|runtime| Self {
            controller,
            ingress: ingress.clone(),
            sink: Arc::new(RiscvWiredSink {
                runtime: runtime.clone(),
                ingress: ingress.clone(),
            }),
            inputs: Mutex::new_initialized(BTreeMap::new()),
            kick,
            physical,
            vcpu_count,
            run_active: AtomicBool::new(false),
            has_activated: AtomicBool::new(false),
        }))
    }

    /// Publishes the run-bound wake target and enables physical IRQ input.
    ///
    /// The target is installed before IRQ input is enabled, so the first
    /// controller publication can never observe a stale run.
    pub(crate) fn activate(self: &Arc<Self>, signals: Arc<RunSignals>) -> AxVmResult {
        self.kick.bind(signals);
        if let Err(error) = self.drain_deferred_ingress() {
            self.kick.clear();
            return Err(error);
        }
        self.run_active.store(true, Ordering::Release);
        if let Err(error) = self.physical.as_ref().map_or(Ok(()), |p| p.start()) {
            self.run_active.store(false, Ordering::Release);
            self.ingress.clear();
            self.kick.clear();
            return Err(error);
        }
        self.has_activated.store(true, Ordering::Release);
        Ok(())
    }

    /// Applies fixed source state at activation and after owner events.
    ///
    /// The ingress is only touched from task context here. A full controller
    /// mailbox already contains the other sources, so an owner event provides a
    /// deterministic drain point without growing the mailbox or blocking an
    /// IRQ callback on the vPLIC mutex.
    fn drain_deferred_ingress(&self) -> AxVmResult {
        let changes = self.ingress.drain();
        if changes.is_empty() {
            return Ok(());
        }
        for (source, edge_pending, level) in changes {
            if edge_pending {
                self.controller.drive(source, None)?;
            }
            if let Some(high) = level {
                self.controller.drive(source, Some(high))?;
            }
        }
        for vcpu_id in 0..self.vcpu_count {
            if let Err(error) = self.kick.kick(vcpu_id) {
                trace!(
                    "RISC-V controller deferred ingress could not wake vCPU {vcpu_id}: {error:?}"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn deactivate(&self) -> AxVmResult {
        let physical = self.physical.as_ref().map_or(Ok(()), |p| p.stop());
        if physical.is_ok() {
            // Physical input is quiesced before the run binding and fixed
            // source state are retired. A callback after this point belongs to
            // no run and must not be replayed by the next activation.
            self.run_active.store(false, Ordering::Release);
            self.ingress.clear();
            self.kick.clear();
        }
        physical
    }

    /// Extracts the narrow delivery capability carried by an entry or exit.
    ///
    /// The port retains only the selected backend. Registration locks,
    /// run services and the physical bridge stay outside guest entry.
    pub(crate) fn delivery_port(&self) -> DeliveryPort {
        DeliveryPort {
            controller: self.controller.clone(),
            vcpu_count: self.vcpu_count,
        }
    }

    fn current_epoch(&self) -> Option<RunEpoch> {
        self.kick.current().map(|signals| signals.epoch())
    }

    fn publish_source_event(&self, event: SourceEvent) -> Result<(), SignalError> {
        let Some(signals) = self.kick.current() else {
            return Err(SignalError::Closed);
        };
        let epoch = match event {
            SourceEvent::Pulse { epoch, .. }
            | SourceEvent::Level { epoch, .. }
            | SourceEvent::Eoi { epoch, .. } => epoch,
        };
        if signals.epoch() != epoch {
            return Err(SignalError::StaleInstance);
        }
        // The APLIC detects transitions, so a final-level mailbox would
        // lose a deassert/reassert after the previous MSI was consumed.
        // Its raw lock serializes input and MMIO. Release it before the kick.
        if let Controller::Aia(aia) = &self.controller {
            let (source, level) = match event {
                SourceEvent::Level {
                    source, asserted, ..
                } => (source, Some(asserted)),
                SourceEvent::Pulse { source, .. } => (source, None),
                SourceEvent::Eoi { .. } => return Err(SignalError::InvalidSource),
            };
            if source.controller != VirtualInterruptController::id(self)
                || !(1..=1023).contains(&source.source)
            {
                return Err(SignalError::InvalidSource);
            }
            return match signals
                .publish_and_kick_from_irq(0, || aia.line(source.source as usize, level))
            {
                Err(SignalError::InactiveTarget) => Ok(()),
                result => result,
            };
        }
        signals.publish_controller_event(event)
    }

    fn validate_source(&self, source: InterruptSourceId) -> AxVmResult<usize> {
        let controller = <Self as VirtualInterruptController>::id(self);
        if source.controller != controller {
            return ax_err!(
                InvalidInput,
                std::format!(
                    "RISC-V controller event targets controller {:?}, expected {:?}",
                    source.controller,
                    controller
                )
            );
        }
        let source_id = usize::try_from(source.source).map_err(|_| {
            AxVmError::invalid_input(
                "submit RISC-V controller event",
                "source does not fit usize",
            )
        })?;
        if source_id == 0 || source_id >= PLIC_NUM_SOURCES {
            return ax_err!(
                InvalidInput,
                std::format!(
                    "RISC-V controller source {source_id} is outside 1..{PLIC_NUM_SOURCES}"
                )
            );
        }
        // Physical inputs are reachable only through a live claim slot.
        // A virtual producer or a copyable software EOI cannot stand in for
        // the real gateway request or the guest's MMIO completion.
        if self
            .physical
            .as_ref()
            .is_some_and(|bridge| bridge.owns_source(source_id))
        {
            return Err(AxVmError::resource_conflict(
                "RISC-V vPLIC input",
                std::format!("source {source_id} belongs to a physical device"),
            ));
        }
        Ok(source_id)
    }
}

/// VM-local port for checking wake conditions and draining queued MSIs.
/// It cannot reach the physical bridge or the registration mutex.
#[derive(Clone)]
pub(crate) struct DeliveryPort {
    controller: Controller,
    vcpu_count: usize,
}

impl DeliveryPort {
    pub(super) fn take_msi(&self) -> Option<[usize; 4]> {
        match &self.controller {
            Controller::Aia(a) => Some(a.take()),
            Controller::Plic(_) => None,
        }
    }

    /// A PLIC write can affect other vCPUs. Single-hart AIA writes are
    /// consumed by the exiting vCPU before its next guest entry.
    pub(crate) fn needs_mmio_wake(&self, addr: GuestPhysAddr) -> bool {
        let (base, len) = match &self.controller {
            Controller::Plic(p) => (p.addr.as_usize(), p.size),
            Controller::Aia(_) => return false,
        };
        let end = base.saturating_add(len);
        let addr = addr.as_usize();
        addr >= base && addr < end
    }

    /// Returns the PLIC level or the presence of queued guest MSIs.
    pub(crate) fn vcpu_has_deliverable_irq(&self, vcpu_id: usize) -> AxVmResult<bool> {
        if vcpu_id >= self.vcpu_count {
            return ax_err!(
                InvalidInput,
                std::format!(
                    "RISC-V vCPU {vcpu_id} is outside the configured range 0..{}",
                    self.vcpu_count
                )
            );
        }
        let plic = match &self.controller {
            Controller::Plic(plic) => plic,
            Controller::Aia(aia) => return Ok(aia.pending()),
        };
        let context_id = 2 * vcpu_id + 1;
        plic.context_deliverable(context_id)
            .map_err(|error| AxVmError::interrupt("derive RISC-V VSEIP state", error))
    }
}

impl Drop for RiscvIrqRuntime {
    fn drop(&mut self) {
        if let Err(error) = self.deactivate() {
            error!("dropping RISC-V vPLIC with outstanding physical IRQ resources: {error}");
        }
    }
}

impl VirtualInterruptController for RiscvIrqRuntime {
    fn id(&self) -> InterruptControllerId {
        InterruptControllerId::new(0)
    }

    fn wired_input(
        &self,
        input: ControllerInputId,
        trigger: InterruptTriggerMode,
    ) -> IrqResult<WiredIrqInput> {
        let source = input.value();
        if source == 0 || source >= PLIC_NUM_SOURCES {
            return Err(IrqError::InvalidInput {
                endpoint: InterruptEndpoint::Wired {
                    controller: <Self as VirtualInterruptController>::id(self),
                    input,
                },
                operation: "open RISC-V controller input",
                detail: std::format!(
                    "source {source} is outside the valid range 1..{PLIC_NUM_SOURCES}"
                ),
            });
        }

        if self
            .physical
            .as_ref()
            .is_some_and(|bridge| bridge.owns_source(source))
        {
            return Err(IrqError::InvalidInput {
                endpoint: InterruptEndpoint::Wired {
                    controller: <Self as VirtualInterruptController>::id(self),
                    input,
                },
                operation: "open RISC-V vPLIC input",
                detail: std::format!("source {source} belongs to a physical device"),
            });
        }

        let mut inputs = self.inputs.lock();
        if let Some((registered_trigger, registered)) = inputs.get(&source) {
            if *registered_trigger != trigger {
                return Err(IrqError::InvalidInput {
                    endpoint: InterruptEndpoint::Wired {
                        controller: <Self as VirtualInterruptController>::id(self),
                        input,
                    },
                    operation: "open RISC-V controller input",
                    detail: std::format!(
                        "source {source} is already registered as {registered_trigger:?}"
                    ),
                });
            }
            return Ok(registered.clone());
        }

        let sink: Arc<dyn WiredIrqSink> = self.sink.clone();
        let registered = WiredIrqInput::new(
            <Self as VirtualInterruptController>::id(self),
            input,
            trigger,
            sink,
        );
        inputs.insert(source, (trigger, registered.clone()));
        Ok(registered)
    }
}

impl InterruptControllerEndpoint for RiscvIrqRuntime {
    type Error = AxVmError;

    fn id(&self) -> InterruptControllerId {
        <Self as VirtualInterruptController>::id(self)
    }

    fn wired_input(
        &self,
        input: ControllerInputId,
        trigger: InterruptTriggerMode,
    ) -> IrqResult<WiredIrqInput> {
        <Self as VirtualInterruptController>::wired_input(self, input, trigger)
    }

    fn submit(&self, event: SourceEvent) -> AxVmResult {
        let epoch = match event {
            SourceEvent::Pulse { epoch, .. }
            | SourceEvent::Level { epoch, .. }
            | SourceEvent::Eoi { epoch, .. } => epoch,
        };
        let Some(current) = self.current_epoch() else {
            return Err(AxVmError::StaleRun {
                expected: epoch.run(),
                current: None,
            });
        };
        if epoch != current {
            return Err(AxVmError::StaleRun {
                expected: epoch.run(),
                current: Some(current.run()),
            });
        }
        if let SourceEvent::Pulse { source, .. } | SourceEvent::Level { source, .. } = event {
            self.validate_source(source)?;
        }
        match self.publish_source_event(event) {
            Ok(()) | Err(SignalError::Closed) => Ok(()),
            Err(error) => Err(AxVmError::interrupt("queue RISC-V interrupt event", error)),
        }
    }
}

impl InterruptControllerOwner for RiscvIrqRuntime {
    type Error = AxVmError;

    fn apply_source(&self, event: SourceEvent) -> AxVmResult {
        let epoch = match event {
            SourceEvent::Pulse { epoch, .. }
            | SourceEvent::Level { epoch, .. }
            | SourceEvent::Eoi { epoch, .. } => epoch,
        };
        let Some(current) = self.current_epoch() else {
            // The run binding is cleared before late controller mailbox
            // events are necessarily consumed. Their epoch is retired and
            // cannot affect a successor run.
            return Ok(());
        };
        if epoch != current {
            return Err(AxVmError::StaleRun {
                expected: epoch.run(),
                current: Some(current.run()),
            });
        }

        match event {
            SourceEvent::Pulse { source, .. } => {
                let source_id = self.validate_source(source)?;
                self.controller.drive(source_id, None)?;
            }
            SourceEvent::Level {
                source, asserted, ..
            } => {
                self.controller
                    .drive(self.validate_source(source)?, Some(asserted))?;
            }
            SourceEvent::Eoi { token, .. } => {
                if token.target.run != epoch.run {
                    return Err(AxVmError::invalid_input(
                        "complete RISC-V controller source",
                        "delivery token belongs to a different VM run",
                    ));
                }
                if token.target.vcpu_id >= self.vcpu_count {
                    return Err(AxVmError::invalid_input(
                        "complete RISC-V controller source",
                        "delivery token targets an unknown vCPU",
                    ));
                }
                let source_id = self.validate_source(token.source)?;
                let Controller::Plic(plic) = &self.controller else {
                    return Err(AxVmError::invalid_config(
                        "APLIC does not accept PLIC completions",
                    ));
                };
                plic.complete_source(source_id).map_err(|error| {
                    AxVmError::interrupt("complete RISC-V controller source", error)
                })?;
            }
        }

        // A source that arrived while the mailbox was full is coalesced in the
        // fixed ingress. Drain it after the accepted event has been applied;
        // the queue cannot contain the same source when it reported capacity,
        // so this preserves per-source ordering without allocating a counter.
        self.drain_deferred_ingress()?;

        // Canonical PLIC state is published before waking any vCPU. The wake
        // path only carries the target identity and never acquires the PLIC
        // mutex from an IRQ/raw guard.
        for vcpu_id in 0..self.vcpu_count {
            if let Err(error) = self.kick.kick(vcpu_id) {
                trace!("RISC-V controller event could not wake vCPU {vcpu_id}: {error:?}");
            }
        }
        Ok(())
    }
}

struct RiscvWiredSink {
    runtime: Weak<RiscvIrqRuntime>,
    ingress: Arc<RiscvIrqIngress>,
}

impl RiscvWiredSink {
    fn endpoint(input: ControllerInputId) -> InterruptEndpoint {
        InterruptEndpoint::Wired {
            controller: InterruptControllerId::new(0),
            input,
        }
    }

    fn backend_error(
        input: ControllerInputId,
        operation: &'static str,
        error: impl std::fmt::Display,
    ) -> IrqError {
        IrqError::Backend {
            endpoint: Self::endpoint(input),
            operation,
            detail: std::format!("{error}"),
        }
    }

    fn drive(
        &self,
        input: ControllerInputId,
        level: Option<bool>,
        operation: &'static str,
    ) -> IrqResult {
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| Self::backend_error(input, operation, "controller is closed"))?;
        let defer = || match level {
            Some(asserted) => self.ingress.record_level(input.value(), asserted),
            None => self.ingress.record_edge(input.value()),
        };

        // Serialize the initial line update with bind. An APLIC transition
        // takes only IRQ-safe locks and must never be replayed over a newer
        // level. The PLIC's sleepable backend still needs its fixed ingress.
        let epoch = {
            let binding = runtime.kick.signals.lock_irqsave();
            let Some(signals) = binding.as_ref() else {
                if runtime.has_activated.load(Ordering::Acquire)
                    && !runtime.run_active.load(Ordering::Acquire)
                {
                    return Ok(());
                }
                if let Controller::Aia(aia) = &runtime.controller {
                    aia.line(input.value(), level);
                    return Ok(());
                }
                let recorded = defer();
                drop(binding);
                return recorded.then_some(()).ok_or_else(|| {
                    Self::backend_error(input, operation, "source is outside the fixed ingress")
                });
            };
            signals.epoch()
        };

        // Publish and wake outside the binding lock. An epoch change or a
        // closed producer gate retires this callback with the old run.
        let source = InterruptSourceId::new(
            VirtualInterruptController::id(runtime.as_ref()),
            input.value() as u32,
            None,
        );
        let event = match level {
            Some(asserted) => SourceEvent::Level {
                epoch,
                source,
                asserted,
            },
            None => SourceEvent::Pulse { epoch, source },
        };
        match runtime.publish_source_event(event) {
            Ok(()) | Err(SignalError::Closed | SignalError::StaleInstance) => Ok(()),
            Err(SignalError::Capacity) if defer() => Ok(()),
            Err(error) => Err(Self::backend_error(input, operation, error)),
        }
    }
}

impl WiredIrqSink for RiscvWiredSink {
    fn set_level(&self, input: ControllerInputId, asserted: bool) -> IrqResult {
        self.drive(input, Some(asserted), "set RISC-V controller line level")
    }

    fn pulse(&self, input: ControllerInputId) -> IrqResult {
        self.drive(input, None, "pulse RISC-V controller input")
    }
}

struct RiscvIrqFactory {
    aia: Option<super::GuestImsic>,
    vm_id: usize,
    vcpu_count: usize,
    base: usize,
    length: usize,
    contexts_num: usize,
    physical_irqs: physical::Mappings,
    physical_target_cpu: usize,
}

struct RiscvIrqDevice {
    runtime: Arc<RiscvIrqRuntime>,
}

impl Device for RiscvIrqDevice {
    fn name(&self) -> &str {
        match self.runtime.controller {
            Controller::Plic(_) => "riscv-vplic",
            Controller::Aia(_) => "riscv-vaplic",
        }
    }

    fn resources(&self) -> &[axdevice_base::Resource] {
        match &self.runtime.controller {
            Controller::Plic(p) => p.resources(),
            Controller::Aia(a) => &a.resources,
        }
    }

    fn read(&self, access: &DeviceAccess, context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        match &self.runtime.controller {
            Controller::Plic(p) => p.read(access, context),
            Controller::Aia(a) => a.read(access, context),
        }
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let plic = match &self.runtime.controller {
            Controller::Aia(a) => return a.write(access, value, context),
            Controller::Plic(p) => p,
        };
        let completion = plic.write_register_with_completion(
            GuestPhysAddr::from_usize(access.address() as usize),
            access.width(),
            value as usize,
        )?;
        if let Some(completion) = completion {
            self.runtime
                .physical
                .as_ref()
                .ok_or(DeviceError::Internal)?
                .complete_source(completion.source())
                .map_err(|error| DeviceError::Backend {
                    operation: "complete physical PLIC claim",
                    detail: std::format!("{error}"),
                })?;
        }
        Ok(())
    }
}

impl DeviceModel for RiscvIrqFactory {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        DeviceRequirements::new().with_mmio(
            ResourceSlot::new("registers")?,
            self.length as u64,
            1,
            ResourceRequest::Fixed(self.base as u64),
        )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::interfaces(
            Some(std::vec![FdtContributionSpec::InterruptController {
                controller: axdevice_base::InterruptControllerId::new(0),
                node: FdtNodeSpec::new(if self.aia.is_some() { "aplic" } else { "plic" })
                    .with_compatible(if self.aia.is_some() {
                        "riscv,aplic"
                    } else {
                        "riscv,plic0"
                    })
                    .with_register(
                        ResourceSlot::new("registers")
                            .expect("static interrupt register slot is valid"),
                    ),
            }]),
            None,
        )
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let (base, length) = context.mmio(&ResourceSlot::new("registers")?)?;
        if base != self.base as u64 || length != self.length as u64 {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build RISC-V interrupt controller",
                detail: "planned MMIO range differs from the machine descriptor".into(),
            });
        }
        let base = usize::try_from(base).map_err(|_| DeviceManagerError::InvalidConfig {
            operation: "build RISC-V interrupt controller",
            detail: "planned MMIO base does not fit the target address width".into(),
        })?;
        let length = usize::try_from(length).map_err(|_| DeviceManagerError::InvalidConfig {
            operation: "build RISC-V interrupt controller",
            detail: "planned MMIO length does not fit the target address width".into(),
        })?;
        let controller = if let Some(file) = self.aia {
            Controller::Aia(Arc::new(aia::Aia::new(base, file.max_id)?))
        } else {
            Controller::Plic(Arc::new(
                VPlicGlobal::new(base.into(), Some(length), self.contexts_num).map_err(
                    |error| DeviceManagerError::InvalidConfig {
                        operation: "build RISC-V interrupt controller",
                        detail: std::format!("{error}"),
                    },
                )?,
            ))
        };
        let runtime = RiscvIrqRuntime::new(
            self.vm_id,
            self.vcpu_count,
            controller,
            self.physical_irqs.clone(),
            self.physical_target_cpu,
        )
        .map_err(|error| DeviceManagerError::InvalidConfig {
            operation: "build RISC-V interrupt controller",
            detail: std::format!("{error}"),
        })?;
        let device: Arc<dyn Device> = Arc::new(RiscvIrqDevice {
            runtime: runtime.clone(),
        });
        let controller: Arc<dyn VirtualInterruptController> = runtime.clone();
        let mut bundle = DeviceBundle::from_registration(DeviceRegistration::Device(device))
            .with_service::<RiscvIrqRuntimeKey>(runtime.clone())?;
        bundle.push(DeviceRegistration::InterruptController(
            ControllerRegistration::new(
                <RiscvIrqRuntime as VirtualInterruptController>::id(&runtime),
                controller,
            ),
        ));
        Ok(bundle)
    }
}

fn validate_vplic_layout(base: usize, length: usize, contexts_num: usize) -> AxVmResult {
    let context_end = contexts_num
        .checked_mul(PLIC_CONTEXT_STRIDE)
        .and_then(|offset| offset.checked_add(PLIC_CONTEXT_CTRL_OFFSET))
        .and_then(|offset| offset.checked_add(PLIC_CONTEXT_CLAIM_COMPLETE_OFFSET))
        .and_then(|offset| base.checked_add(offset))
        .ok_or_else(|| ax_err_type!(InvalidInput, "virtual PLIC context range overflow"))?;
    let region_end = base
        .checked_add(length)
        .ok_or_else(|| ax_err_type!(InvalidInput, "virtual PLIC region range overflow"))?;
    if region_end <= context_end {
        return ax_err!(
            InvalidInput,
            format_args!(
                "virtual PLIC range [{base:#x}, {region_end:#x}) does not cover {contexts_num} \
                 contexts"
            )
        );
    }
    Ok(())
}

/// Plans the VM-local interrupt controller at the firmware window.
pub(crate) fn model(
    aia: Option<super::GuestImsic>,
    vm_id: usize,
    vcpu_count: usize,
    (base, length): (usize, usize),
    physical_irqs: &[crate::config::PassthroughInterrupt],
    physical_target_cpu: usize,
    usage: GuestIrqUse,
) -> AxVmResult<Arc<dyn DeviceModel>> {
    let expected_contexts = vcpu_count
        .checked_mul(2)
        .ok_or_else(|| ax_err_type!(InvalidInput, "RISC-V controller context count overflow"))?;
    if aia.is_none() {
        validate_vplic_layout(base, length, expected_contexts)?;
    }
    Ok(Arc::new(RiscvIrqFactory {
        aia,
        vm_id,
        vcpu_count,
        base,
        length,
        contexts_num: expected_contexts,
        physical_irqs: physical::resolve_mappings(physical_irqs, usage)?,
        physical_target_cpu,
    }))
}

struct RiscvPhysicalExternalIngress;

#[ax_plat::impl_extern_trait]
impl ax_irq::riscv64_hv::RiscvHvIrqSink for RiscvPhysicalExternalIngress {
    fn publish_physical_external_claim(
        token: ExternalClaimToken,
    ) -> Result<(), ExternalClaimToken> {
        physical::publish_physical_claim_from_irq(token)
    }
}

#[cfg(test)]
mod tests {
    use axdevice_base::{ControllerInputId, InterruptTriggerMode};
    use axvm_types::GuestPhysAddr;

    use super::*;

    fn runtime() -> Arc<RiscvIrqRuntime> {
        let vplic = Arc::new(
            VPlicGlobal::new(GuestPhysAddr::from(0x0c00_0000), Some(0x60_0000), 4).unwrap(),
        );
        RiscvIrqRuntime::new(
            7,
            2,
            Controller::Plic(vplic),
            physical::resolve_mappings(&[], GuestIrqUse::InterruptOnly).unwrap(),
            0,
        )
        .unwrap()
    }

    #[test]
    fn repeated_wired_input_claims_share_state_and_reject_trigger_conflicts() {
        let runtime = runtime();
        let input = ControllerInputId::new(10);

        let first = InterruptControllerEndpoint::wired_input(
            &*runtime,
            input,
            InterruptTriggerMode::LevelTriggered,
        )
        .unwrap();
        let second = InterruptControllerEndpoint::wired_input(
            &*runtime,
            input,
            InterruptTriggerMode::LevelTriggered,
        )
        .unwrap();

        assert_eq!(first.input(), second.input());
        assert!(
            InterruptControllerEndpoint::wired_input(
                &*runtime,
                input,
                InterruptTriggerMode::EdgeTriggered,
            )
            .is_err()
        );
    }

    #[test]
    fn level_transition_is_deferred_without_a_bound_run() {
        let runtime = runtime();
        let line = InterruptControllerEndpoint::wired_input(
            &*runtime,
            ControllerInputId::new(10),
            InterruptTriggerMode::LevelTriggered,
        )
        .unwrap()
        .connect()
        .unwrap();

        // A callback without a bound run must not take the task-only state
        // mutex. The next task owner drains the fixed ingress instead.
        line.assert().unwrap();
        assert!(!runtime.controller.is_pending(10).unwrap());
        runtime.drain_deferred_ingress().unwrap();
        assert!(runtime.controller.is_pending(10).unwrap());

        line.deassert().unwrap();
        runtime.drain_deferred_ingress().unwrap();
        assert!(!runtime.controller.is_pending(10).unwrap());
    }

    #[test]
    fn edge_pulses_share_the_pre_run_pending_state() {
        let runtime = runtime();
        let line = InterruptControllerEndpoint::wired_input(
            &*runtime,
            ControllerInputId::new(10),
            InterruptTriggerMode::EdgeTriggered,
        )
        .unwrap()
        .connect()
        .unwrap();

        line.pulse().unwrap();
        line.pulse().unwrap();
        assert!(runtime.ingress.edge_pending[10].load(Ordering::Acquire));
        runtime.drain_deferred_ingress().unwrap();
        assert!(!runtime.ingress.edge_pending[10].load(Ordering::Acquire));
        assert!(runtime.controller.is_pending(10).unwrap());
    }

    #[test]
    fn wired_edge_is_deferred_when_the_active_ingress_is_full() {
        let runtime = runtime();
        let line = InterruptControllerEndpoint::wired_input(
            &*runtime,
            ControllerInputId::new(100),
            InterruptTriggerMode::EdgeTriggered,
        )
        .unwrap()
        .connect()
        .unwrap();
        let signals = RunSignals::new(crate::RunId::new(crate::VmKey::new(7, 1), 1), 1).unwrap();
        runtime.kick.bind(signals.clone());

        for source in 1..=64 {
            signals
                .publish_controller_event(SourceEvent::Pulse {
                    epoch: signals.epoch(),
                    source: InterruptSourceId::new(InterruptControllerId::new(0), source, None),
                })
                .unwrap();
        }

        line.pulse().unwrap();
        assert!(runtime.ingress.edge_pending[100].load(Ordering::Acquire));
        InterruptControllerOwner::apply_source(
            &*runtime,
            SourceEvent::Pulse {
                epoch: signals.epoch(),
                source: InterruptSourceId::new(InterruptControllerId::new(0), 200, None),
            },
        )
        .unwrap();
        runtime.kick.clear();
        assert!(!runtime.ingress.edge_pending[100].load(Ordering::Acquire));
        assert!(runtime.controller.is_pending(100).unwrap());
    }

    #[test]
    fn retired_run_drops_new_wired_input() {
        let runtime = runtime();
        runtime.has_activated.store(true, Ordering::Release);
        let line = InterruptControllerEndpoint::wired_input(
            &*runtime,
            ControllerInputId::new(10),
            InterruptTriggerMode::EdgeTriggered,
        )
        .unwrap()
        .connect()
        .unwrap();

        line.pulse().unwrap();
        assert!(!runtime.ingress.edge_pending[10].load(Ordering::Acquire));
    }
}
