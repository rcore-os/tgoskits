//! Deferred physical PLIC claims backing guest-owned vPLIC sources.

use std::{
    boxed::Box,
    hint::spin_loop,
    mem, ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering},
    },
    vec::Vec,
};

use ax_plat::irq::riscv64_hv::{HostPlicBinding, RiscvPlicClaimToken};
use ax_std::os::arceos::sync::RawSpinLock;
use axvm_types::InterruptTriggerMode;
use riscv_vplic::{PLIC_NUM_SOURCES, VPlicGlobal};

use super::RunKickBinding;
use crate::{
    AxVmError, AxVmResult, ThreadHandle, ax_err, host::task::IrqNotification, sync::MutexExt,
};

const PHYSICAL_IRQ_WORKER_STACK_SIZE: usize = 0x20_000;

static PHYSICAL_PLIC_ROUTES: [PhysicalRouteSlot; PLIC_NUM_SOURCES] =
    [const { PhysicalRouteSlot::new() }; PLIC_NUM_SOURCES];

/// Offers one host claim token to the bridge registered for its host line.
///
/// The dynamic platform calls this from hard-IRQ context. A missing route, a
/// mismatched binding, or an occupied claim phase returns
/// the original token so the platform keeps and completes its own claim.
pub(super) fn publish_physical_claim_from_irq(
    token: RiscvPlicClaimToken,
) -> Result<(), RiscvPlicClaimToken> {
    let index = token.irq().hwirq.0 as usize;
    let Some(route) = PHYSICAL_PLIC_ROUTES
        .get(index)
        .and_then(PhysicalRouteSlot::read)
    else {
        return Err(token);
    };
    route.binding.publish_from_irq(token)
}

/// One source's host-claim ownership.
///
/// The token moves `Ingress -> Injecting -> Delivered -> Completing -> Idle`. Teardown can
/// take either `Ingress` or `Delivered`; `Completing` belongs to the one path
/// currently completing the host claim, so a concurrent guest EOI or stop
/// drain cannot take the same token twice.
enum ClaimPhase {
    /// No host claim is owned.
    Idle,
    /// The platform token was accepted from hard IRQ context; the vPLIC input
    /// is not visible to the guest yet.
    Ingress(RiscvPlicClaimToken),
    /// The worker owns the token while it updates the sleepable vPLIC.
    /// A running vCPU can complete the input before that update returns.
    Injecting { eoi: bool },
    /// The vPLIC input is visible; the guest owns the completion path.
    Delivered(RiscvPlicClaimToken),
    /// One task-context path has taken the token to complete the host claim.
    Completing,
}

impl ClaimPhase {
    #[cfg(test)]
    fn is_ingress(&self) -> bool {
        matches!(self, Self::Ingress(_))
    }

    #[cfg(test)]
    fn is_delivered(&self) -> bool {
        matches!(self, Self::Delivered(_))
    }
}

/// A token taken out of a [`ClaimPhase`] for one completion path.
struct ClaimOwner {
    token: RiscvPlicClaimToken,
    delivered: bool,
}

/// Control and claim ownership of one guest physical source.
///
/// The IRQ-save lock protects only token transfers and the final non-sleeping
/// hardware completion. Never acquire the sleepable vPLIC mutex under it.
struct SourceState {
    host: Option<HostPlicBinding>,
    accepting: bool,
    claim: ClaimPhase,
}

impl SourceState {
    const fn new() -> Self {
        Self {
            host: None,
            accepting: false,
            claim: ClaimPhase::Idle,
        }
    }

    /// Moves a token out of the phase when the requested owner path may take
    /// it, and leaves `Completing` in place until the caller finishes.
    fn take_claim(&mut self, from_ingress: bool, from_delivered: bool) -> Option<ClaimOwner> {
        match mem::replace(&mut self.claim, ClaimPhase::Completing) {
            ClaimPhase::Ingress(token) if from_ingress => Some(ClaimOwner {
                token,
                delivered: false,
            }),
            ClaimPhase::Delivered(token) if from_delivered => Some(ClaimOwner {
                token,
                delivered: true,
            }),
            other => {
                self.claim = other;
                None
            }
        }
    }
}

pub(super) struct PhysicalIrqBridge {
    shared: Arc<PhysicalBridgeShared>,
    bindings: Box<[Arc<PhysicalSourceBinding>]>,
    registrations: Mutex<Vec<PhysicalRouteRegistration>>,
    worker: Mutex<Option<ThreadHandle>>,
    running: AtomicBool,
    stopping: AtomicBool,
}

impl PhysicalIrqBridge {
    pub(super) fn new(
        vm_id: usize,
        vplic: Arc<VPlicGlobal>,
        kick: Arc<RunKickBinding>,
        vcpu_count: usize,
        routes: &[crate::config::PassthroughInterrupt],
        target_cpu: usize,
    ) -> AxVmResult<Arc<Self>> {
        let shared = Arc::new(PhysicalBridgeShared {
            vm_id,
            vplic,
            kick,
            vcpu_count,
            notify: IrqNotification::new(),
            stopping: AtomicBool::new(false),
        });
        let mut bindings = Vec::with_capacity(routes.len());
        for route in routes {
            let source = route.source as usize;
            if source == 0 || source >= PLIC_NUM_SOURCES {
                return ax_err!(
                    InvalidInput,
                    std::format!(
                        "RISC-V physical PLIC source {} is outside 1..{PLIC_NUM_SOURCES}",
                        route.source
                    )
                );
            }
            if bindings
                .iter()
                .any(|binding: &Arc<PhysicalSourceBinding>| binding.guest_source == source)
            {
                return ax_err!(
                    AlreadyExists,
                    std::format!("RISC-V physical PLIC source {source} is configured twice")
                );
            }
            bindings.push(Arc::new(PhysicalSourceBinding {
                guest_source: source,
                trigger: route.trigger,
                target_cpu,
                shared: shared.clone(),
                state: RawSpinLock::new(SourceState::new()),
            }));
        }
        Ok(Arc::new(Self {
            shared,
            bindings: bindings.into_boxed_slice(),
            registrations: Mutex::new(Vec::new()),
            worker: Mutex::new(None),
            running: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        }))
    }

    /// Starts one execution period's physical IRQ bridge.
    ///
    /// A successful stop returns the bridge to the startable state, so a VM
    /// reset (stop followed by start) can install the next run's routes. An
    /// empty passthrough list needs no worker because no physical claim can
    /// enter the bridge.
    pub(super) fn start(self: &Arc<Self>) -> AxVmResult {
        if self.stopping.load(Ordering::Acquire) {
            return Err(AxVmError::resource_conflict(
                "RISC-V physical IRQ bridge",
                "start conflicts with an in-progress stop",
            ));
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Err(error) = self.start_once() {
            self.running.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }

    fn start_once(self: &Arc<Self>) -> AxVmResult {
        if !self.bindings.is_empty() {
            self.start_worker()?;
        }
        if let Err(error) = self.install_and_activate_routes() {
            // A failed start retires exactly the routes it installed. This is
            // the same retirement a stop runs, so a retry sees one state path.
            return match self.retire_once() {
                Ok(()) => Err(error),
                Err(rollback) => Err(AxVmError::lifecycle_rollback(
                    "start RISC-V physical IRQ bridge",
                    error,
                    rollback,
                )),
            };
        }
        Ok(())
    }

    pub(super) fn stop(&self) -> AxVmResult {
        if self.stopping.swap(true, Ordering::AcqRel) {
            return Err(AxVmError::resource_conflict(
                "RISC-V physical IRQ bridge",
                "stop is already in progress",
            ));
        }
        let result = self.retire_once();
        // Publish `running = false` before reopening the stopping gate: a
        // concurrent start either sees the in-progress stop or the retired
        // bridge, never a stale running snapshot.
        if result.is_ok() {
            self.running.store(false, Ordering::Release);
        }
        self.stopping.store(false, Ordering::Release);
        result
    }

    /// Runs the retirement steps; `running` is cleared only when every step
    /// succeeded, so a failed stop stays retryable instead of reporting a
    /// second call as a successful no-op.
    ///
    /// Only bindings whose route this bridge installed are masked. A source
    /// that conflicted with another VM was resolved and registered (slot
    /// registration is idempotent and shared by host identity), but this
    /// bridge never owned its route or enabled it, so disabling it would stop
    /// the other VM's source.
    fn retire_once(&self) -> AxVmResult {
        for binding in &self.bindings {
            binding.set_accepting(false);
        }

        let owned = self.registrations.lock_unpoisoned().len();
        let mut first_error = None;
        for binding in &self.bindings[..owned] {
            let Some(host) = binding.host_binding() else {
                continue;
            };
            if let Err(error) = ax_plat::irq::riscv64_hv::deactivate_guest_plic_irq(host)
                && first_error.is_none()
            {
                first_error = Some(AxVmError::interrupt(
                    "deactivate RISC-V guest PLIC source",
                    std::format!("{error:?}"),
                ));
            }
        }
        // New ingress is rejected above and every owned physical source is
        // masked, so the worker can be joined before outstanding claims are
        // drained.
        if let Err(error) = self.stop_worker() {
            // The worker may still be running; do not race it with the claim
            // drain. Keep routes, tokens and phases for a retry.
            return Err(first_error.unwrap_or(error));
        }
        if let Err(error) = self.release_outstanding_claims()
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        if let Some(error) = first_error {
            // A failed retirement keeps the route and claim state reachable so
            // the management owner can retry instead of seeing a successful
            // no-op. The retained route registrations keep the same owned
            // prefix for that retry.
            return Err(error);
        }
        self.registrations.lock_unpoisoned().clear();
        Ok(())
    }

    pub(super) fn complete_source(&self, source: usize) {
        let Some(binding) = self
            .bindings
            .iter()
            .find(|binding| binding.guest_source == source)
        else {
            return;
        };
        binding.complete_source();
    }

    fn start_worker(self: &Arc<Self>) -> AxVmResult {
        self.shared.stopping.store(false, Ordering::Release);
        let bridge = self.clone();
        let worker = {
            // SAFETY: no OS extension or affinity capability is transferred;
            // the worker closure and bridge reference move exactly once.
            crate::host::task::builder(std::format!("VM[{}]-plic-physical", self.shared.vm_id))
                .stack_size(PHYSICAL_IRQ_WORKER_STACK_SIZE)
                .spawn(move || bridge.run_worker())
        }
        .map_err(|error| AxVmError::host("start RISC-V physical IRQ worker", error))?;
        *self.worker.lock_unpoisoned() = Some(worker);
        Ok(())
    }

    fn install_and_activate_routes(&self) -> AxVmResult {
        // Resolve and register every host slot before any route is published
        // or any physical source is enabled, so an early edge cannot arrive
        // without a binding.
        for binding in &self.bindings {
            let irq =
                ax_plat::irq::riscv64_hv::resolve_guest_plic_source(binding.guest_source as u32)
                    .map_err(|error| {
                        AxVmError::interrupt(
                            "resolve RISC-V guest PLIC source",
                            std::format!("{error:?}"),
                        )
                    })?;
            let lease =
                ax_plat::irq::riscv64_hv::register_guest_plic_irq(irq).map_err(|error| {
                    AxVmError::interrupt(
                        "register RISC-V guest PLIC source",
                        std::format!("{error:?}"),
                    )
                })?;
            binding.set_host(lease)?;
        }

        {
            let mut registrations = self.registrations.lock_unpoisoned();
            for binding in &self.bindings {
                let host = binding
                    .host_binding()
                    .expect("every binding has a host slot before route install");
                registrations.push(PhysicalRouteRegistration::install(
                    binding,
                    host.irq().hwirq.0 as usize,
                )?);
            }
        }

        for binding in &self.bindings {
            let host = binding
                .host_binding()
                .expect("every binding has a host slot before activation");
            binding.set_accepting(true);
            if let Err(error) =
                ax_plat::irq::riscv64_hv::activate_guest_plic_irq(host, binding.target_cpu)
            {
                binding.set_accepting(false);
                return Err(AxVmError::interrupt(
                    "activate RISC-V guest PLIC source",
                    std::format!("{error:?}"),
                ));
            }
        }
        Ok(())
    }

    fn stop_worker(&self) -> AxVmResult {
        self.shared.stopping.store(true, Ordering::Release);
        self.shared.notify.notify();
        let worker = self.worker.lock_unpoisoned().take();
        worker
            .map_or(Ok(0), |worker| worker.join())
            .map(|_exit_code| ())
            .map_err(|error| AxVmError::host("join RISC-V physical IRQ worker", error))
    }

    fn run_worker(&self) {
        loop {
            self.shared.notify.wait();
            if self.shared.stopping.load(Ordering::Acquire) {
                break;
            }
            for binding in &self.bindings {
                binding.drain_ingress();
            }
        }
    }

    /// Drains every claim the platform still owns for this bridge.
    ///
    /// A claim can only be released through its token; the bare guest source
    /// number never identifies a host claim. A claim already owned by another
    /// completion path makes the stop fail and retry instead of reporting a
    /// completed retirement.
    fn release_outstanding_claims(&self) -> AxVmResult {
        let mut first_error = None;
        for binding in &self.bindings {
            if let Err(error) = binding.drain_for_stop()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    #[cfg(test)]
    pub(super) fn drain_ingress_for_test(&self) {
        for binding in &self.bindings {
            binding.drain_ingress();
        }
    }
}

impl Drop for PhysicalIrqBridge {
    fn drop(&mut self) {
        if self.running.load(Ordering::Acquire) {
            warn!(
                "VM[{}] physical PLIC bridge dropped while active",
                self.shared.vm_id
            );
        }
    }
}

struct PhysicalBridgeShared {
    vm_id: usize,
    vplic: Arc<VPlicGlobal>,
    kick: Arc<RunKickBinding>,
    vcpu_count: usize,
    notify: IrqNotification,
    stopping: AtomicBool,
}

struct PhysicalSourceBinding {
    /// Guest PLIC source this binding injects and completes.
    guest_source: usize,
    trigger: InterruptTriggerMode,
    target_cpu: usize,
    shared: Arc<PhysicalBridgeShared>,
    state: RawSpinLock<SourceState>,
}

impl PhysicalSourceBinding {
    /// Accepts one host claim token into this binding.
    ///
    /// A transient control-side borrow must not discard an edge.
    fn publish_from_irq(&self, token: RiscvPlicClaimToken) -> Result<(), RiscvPlicClaimToken> {
        let mut state = self.state.lock_irqsave();
        if !state.accepting || state.host != Some(token.binding()) {
            return Err(token);
        }
        if !matches!(state.claim, ClaimPhase::Idle) {
            return Err(token);
        }
        state.claim = ClaimPhase::Ingress(token);
        drop(state);
        self.shared.notify.notify();
        Ok(())
    }

    fn set_accepting(&self, accepting: bool) {
        self.state.lock_irqsave().accepting = accepting;
    }

    fn set_host(&self, host: HostPlicBinding) -> AxVmResult {
        let mut state = self.state.lock_irqsave();
        if !matches!(state.claim, ClaimPhase::Idle) {
            return Err(AxVmError::resource_conflict(
                "start RISC-V physical IRQ bridge",
                "a host claim from the previous run is still owned",
            ));
        }
        state.host = Some(host);
        Ok(())
    }

    fn host_binding(&self) -> Option<HostPlicBinding> {
        self.state.lock_irqsave().host
    }

    fn begin_injection(&self) -> Option<ClaimOwner> {
        let mut state = self.state.lock_irqsave();
        let owner = state.take_claim(true, false)?;
        state.claim = ClaimPhase::Injecting { eoi: false };
        Some(owner)
    }

    /// Publishes a deferred claim to the guest as its vPLIC input.
    fn drain_ingress(&self) {
        let Some(owner) = self.begin_injection() else {
            return;
        };
        let inject = match self.trigger {
            InterruptTriggerMode::EdgeTriggered => self.shared.vplic.set_pending(self.guest_source),
            InterruptTriggerMode::LevelTriggered => self
                .shared
                .vplic
                .set_irq_line_level(self.guest_source, true)
                .map(|_| ()),
        };
        if let Err(error) = inject {
            // The claim never became visible to the guest. Complete it now;
            // if the host completion also fails, `finish_claim` restores the
            // claim to `Ingress` so teardown can retry it.
            if let Err(completion) = self.finish_claim(owner) {
                warn!(
                    "VM[{}] failed to complete physical PLIC source {} after a vPLIC injection \
                     failure: {completion}",
                    self.shared.vm_id, self.guest_source
                );
            }
            warn!(
                "VM[{}] failed to publish physical PLIC source {} into vPLIC: {error}",
                self.shared.vm_id, self.guest_source
            );
            return;
        }

        self.finish_injection(owner);
    }

    fn finish_injection(&self, mut owner: ClaimOwner) {
        owner.delivered = true;
        {
            let mut state = self.state.lock_irqsave();
            if matches!(state.claim, ClaimPhase::Injecting { eoi: true }) {
                state.claim = ClaimPhase::Completing;
                drop(state);
                self.finish_delivery(owner);
                return;
            }
            state.claim = ClaimPhase::Delivered(owner.token);
        }
        for vcpu_id in 0..self.shared.vcpu_count {
            // The vPLIC pending state is visible before this task-context wake.
            if let Err(error) = self.shared.kick.kick(vcpu_id) {
                warn!(
                    "VM[{}] failed to wake vCPU {vcpu_id} for physical PLIC source {}: {error:?}",
                    self.shared.vm_id, self.guest_source
                );
            }
        }
    }

    /// Finishes the one claim the guest completed through the vPLIC.
    fn complete_source(&self) {
        let owner = {
            let mut state = self.state.lock_irqsave();
            if let ClaimPhase::Injecting { eoi } = &mut state.claim {
                *eoi = true;
                return;
            }
            state.take_claim(false, true)
        };
        let Some(owner) = owner else {
            return;
        };
        self.finish_delivery(owner);
    }

    fn finish_delivery(&self, owner: ClaimOwner) {
        // A retired level source must not keep the vPLIC line asserted while
        // the host claim is being completed.
        self.lower_virtual_input();
        if let Err(error) = self.finish_claim(owner) {
            warn!(
                "VM[{}] failed to complete the host claim of physical PLIC source {}: {error}",
                self.shared.vm_id, self.guest_source
            );
        }
    }

    /// Takes and completes any claim teardown still owns.
    fn drain_for_stop(&self) -> AxVmResult {
        let owner = {
            let mut state = self.state.lock_irqsave();
            if matches!(
                state.claim,
                ClaimPhase::Completing | ClaimPhase::Injecting { .. }
            ) {
                return Err(AxVmError::resource_conflict(
                    "drain RISC-V guest PLIC claim",
                    "another completion path still owns the host claim",
                ));
            }
            state.take_claim(true, true)
        };
        let Some(owner) = owner else {
            return Ok(());
        };

        if owner.delivered
            && let Err(error) = self.clear_virtual_input()
        {
            self.restore_claim(owner);
            return Err(error);
        }
        self.finish_claim(owner).map_err(|error| {
            AxVmError::interrupt(
                "drain RISC-V guest PLIC claim",
                std::format!("physical PLIC source {}: {error}", self.guest_source),
            )
        })
    }

    /// Completes the host claim and publishes `Idle` only after success.
    ///
    /// On failure the original phase and token are restored, so the next stop
    /// retries the same host transaction instead of observing a successful
    /// no-op or dropping the only completion owner.
    fn finish_claim(&self, owner: ClaimOwner) -> AxVmResult {
        // Publish Idle before a new physical edge can enter this binding.
        // Ingress drops the platform slot lock before acquiring this lock.
        let mut state = self.state.lock_irqsave();
        match ax_plat::irq::riscv64_hv::complete_guest_plic_claim(owner.token) {
            Ok(()) => {
                state.claim = ClaimPhase::Idle;
                Ok(())
            }
            Err(failure) => {
                let (token, error) = failure.into_parts();
                state.claim = if owner.delivered {
                    ClaimPhase::Delivered(token)
                } else {
                    ClaimPhase::Ingress(token)
                };
                drop(state);
                Err(AxVmError::interrupt(
                    "complete RISC-V guest PLIC claim",
                    std::format!("{error:?}"),
                ))
            }
        }
    }

    fn restore_claim(&self, owner: ClaimOwner) {
        let mut state = self.state.lock_irqsave();
        debug_assert!(matches!(state.claim, ClaimPhase::Completing));
        state.claim = if owner.delivered {
            ClaimPhase::Delivered(owner.token)
        } else {
            ClaimPhase::Ingress(owner.token)
        };
    }

    fn lower_virtual_input(&self) {
        if self.trigger == InterruptTriggerMode::LevelTriggered
            && let Err(error) = self
                .shared
                .vplic
                .set_irq_line_level(self.guest_source, false)
        {
            warn!(
                "VM[{}] failed to lower completed physical PLIC source {}: {error}",
                self.shared.vm_id, self.guest_source
            );
        }
    }

    fn clear_virtual_input(&self) -> AxVmResult {
        let result = match self.trigger {
            InterruptTriggerMode::EdgeTriggered => {
                self.shared.vplic.clear_pending(self.guest_source)
            }
            InterruptTriggerMode::LevelTriggered => self
                .shared
                .vplic
                .set_irq_line_level(self.guest_source, false)
                .map(|_| ()),
        };
        result.map_err(|error| {
            AxVmError::interrupt(
                "clear virtual PLIC input during teardown",
                std::format!("physical source {}: {error}", self.guest_source),
            )
        })
    }
}

struct PhysicalRouteSlot {
    binding: AtomicPtr<PhysicalSourceBinding>,
    readers: AtomicUsize,
}

impl PhysicalRouteSlot {
    const fn new() -> Self {
        Self {
            binding: AtomicPtr::new(ptr::null_mut()),
            readers: AtomicUsize::new(0),
        }
    }

    /// Borrows the published binding while keeping its route-owned reference
    /// alive.
    fn read(&self) -> Option<RouteReadGuard<'_>> {
        self.readers.fetch_add(1, Ordering::Acquire);
        let binding = self.binding.load(Ordering::Acquire);
        if binding.is_null() {
            self.readers.fetch_sub(1, Ordering::Release);
            return None;
        }
        // SAFETY: route removal first clears `binding`, then waits for this
        // reader count to reach zero before dropping the route-owned Arc.
        Some(RouteReadGuard {
            slot: self,
            binding: unsafe { &*binding },
        })
    }
}

struct RouteReadGuard<'a> {
    slot: &'a PhysicalRouteSlot,
    binding: &'a PhysicalSourceBinding,
}

impl Drop for RouteReadGuard<'_> {
    fn drop(&mut self) {
        self.slot.readers.fetch_sub(1, Ordering::Release);
    }
}

struct PhysicalRouteRegistration {
    host_hwirq: usize,
    binding: usize,
}

impl PhysicalRouteRegistration {
    fn install(binding: &Arc<PhysicalSourceBinding>, host_hwirq: usize) -> AxVmResult<Self> {
        if host_hwirq == 0 || host_hwirq >= PLIC_NUM_SOURCES {
            return Err(AxVmError::invalid_input(
                "install RISC-V physical PLIC route",
                std::format!("host line {host_hwirq} is outside the PLIC source range"),
            ));
        }
        let raw = Arc::into_raw(binding.clone()) as *mut PhysicalSourceBinding;
        if PHYSICAL_PLIC_ROUTES[host_hwirq]
            .binding
            .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: this raw pointer came from `Arc::into_raw` above and was
            // not published because the compare-exchange failed.
            drop(unsafe { Arc::from_raw(raw) });
            return Err(AxVmError::resource_conflict(
                "RISC-V physical PLIC route",
                std::format!("host line {host_hwirq} is already assigned to another VM"),
            ));
        }
        Ok(Self {
            host_hwirq,
            binding: raw as usize,
        })
    }
}

impl Drop for PhysicalRouteRegistration {
    fn drop(&mut self) {
        let route = &PHYSICAL_PLIC_ROUTES[self.host_hwirq];
        let expected = self.binding as *mut PhysicalSourceBinding;
        if route
            .binding
            .compare_exchange(
                expected,
                ptr::null_mut(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            warn!(
                "RISC-V physical PLIC route {} changed before its owner released it",
                self.host_hwirq
            );
            return;
        }
        while route.readers.load(Ordering::Acquire) != 0 {
            spin_loop();
        }
        // SAFETY: installation transferred exactly one strong reference into
        // this route. The pointer is now unpublished and all readers exited.
        drop(unsafe { Arc::from_raw(expected) });
    }
}

#[cfg(test)]
mod tests {
    use axvm_types::GuestPhysAddr;

    use super::*;

    fn bridge(trigger: InterruptTriggerMode) -> Arc<PhysicalIrqBridge> {
        let vplic = Arc::new(
            VPlicGlobal::new(GuestPhysAddr::from(0x0c00_0000), Some(0x60_0000), 2).unwrap(),
        );
        PhysicalIrqBridge::new(
            7,
            vplic,
            Arc::new(RunKickBinding::new()),
            1,
            &[crate::config::PassthroughInterrupt { source: 8, trigger }],
            0,
        )
        .unwrap()
    }

    fn bridge_without_routes() -> Arc<PhysicalIrqBridge> {
        let vplic = Arc::new(
            VPlicGlobal::new(GuestPhysAddr::from(0x0c00_0000), Some(0x60_0000), 2).unwrap(),
        );
        PhysicalIrqBridge::new(7, vplic, Arc::new(RunKickBinding::new()), 1, &[], 0).unwrap()
    }

    fn has_ingress_claim(binding: &PhysicalSourceBinding) -> bool {
        binding.state.lock_irqsave().claim.is_ingress()
    }

    fn has_delivered_claim(binding: &PhysicalSourceBinding) -> bool {
        binding.state.lock_irqsave().claim.is_delivered()
    }

    #[test]
    fn a_completed_stop_does_not_permanently_close_the_bridge() {
        let bridge = bridge_without_routes();

        // Retiring an idle bridge has no worker or claim to stop. The same
        // lifecycle object must still accept the next run afterwards.
        bridge.stop().unwrap();
        bridge.start().unwrap();
        bridge.stop().unwrap();
    }

    #[test]
    fn hard_irq_publication_only_sets_preallocated_ingress_state() {
        let bridge = bridge(InterruptTriggerMode::EdgeTriggered);
        let binding = &bridge.bindings[0];
        let lease = test_lease(8);
        binding.set_host(lease).unwrap();
        binding.set_accepting(true);

        assert!(binding.publish_from_irq(test_token(lease)).is_ok());
        assert!(!bridge.shared.vplic.is_pending(8).unwrap());
        assert!(has_ingress_claim(binding));

        // The binding owns one claim at a time: a second token is refused and
        // returned to the platform.
        assert!(binding.publish_from_irq(test_token(lease)).is_err());

        bridge.drain_ingress_for_test();
        assert!(bridge.shared.vplic.is_pending(8).unwrap());
        assert!(has_delivered_claim(binding));
    }

    #[test]
    fn eoi_during_injection_is_retained_by_the_worker() {
        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        let binding = &bridge.bindings[0];
        let lease = test_lease(8);
        binding.set_host(lease).unwrap();
        binding.set_accepting(true);
        binding.publish_from_irq(test_token(lease)).unwrap();
        let owner = binding.begin_injection().unwrap();
        bridge.shared.vplic.set_irq_line_level(8, true).unwrap();
        bridge.complete_source(8);
        assert!(bridge.shared.vplic.is_pending(8).unwrap());
        assert!(binding.drain_for_stop().is_err());
        binding.finish_injection(owner);
        assert!(!bridge.shared.vplic.is_pending(8).unwrap());
        // The host-test platform refuses completion. Preserve the token for stop.
        assert!(has_delivered_claim(binding));
    }

    #[test]
    fn a_completion_in_progress_refuses_new_ingress_and_stop() {
        let bridge = bridge(InterruptTriggerMode::EdgeTriggered);
        let binding = &bridge.bindings[0];
        let lease = test_lease(8);
        binding.set_host(lease).unwrap();
        binding.set_accepting(true);
        assert!(binding.publish_from_irq(test_token(lease)).is_ok());
        bridge.drain_ingress_for_test();

        let owner = {
            let mut state = binding.state.lock_irqsave();
            state
                .take_claim(false, true)
                .expect("the delivered claim has one owner")
        };
        // A token arriving while the host completion owns the claim must go
        // back to the platform; it cannot be cached behind the completion.
        assert!(binding.publish_from_irq(test_token(lease)).is_err());
        // Teardown must report a retryable stop, not a completed retirement.
        assert!(binding.drain_for_stop().is_err());

        binding.restore_claim(owner);
        assert!(has_delivered_claim(binding));
    }

    #[test]
    fn stop_after_partial_start_does_not_report_success() {
        let bridge = bridge(InterruptTriggerMode::EdgeTriggered);
        let binding = &bridge.bindings[0];
        // Simulate a start that installed the route and enabled the source but
        // never reached `running = true` because a later step failed.
        binding.set_host(test_lease(8)).unwrap();
        bridge
            .registrations
            .lock_unpoisoned()
            .push(PhysicalRouteRegistration::install(binding, 12).unwrap());

        assert!(bridge.stop().is_err());
        assert!(!bridge.running.load(Ordering::Acquire));

        bridge.registrations.lock_unpoisoned().clear();
        assert!(PHYSICAL_PLIC_ROUTES[12].read().is_none());
    }

    #[test]
    fn failed_completion_keeps_the_token_for_a_retried_stop() {
        let bridge = bridge(InterruptTriggerMode::EdgeTriggered);
        let binding = &bridge.bindings[0];
        let lease = test_lease(8);
        binding.set_host(lease).unwrap();
        binding.set_accepting(true);
        assert!(binding.publish_from_irq(test_token(lease)).is_ok());
        bridge.drain_ingress_for_test();
        assert!(has_delivered_claim(binding));

        // The test platform interface rejects completion, so guest EOI must
        // keep the token and the delivered phase instead of dropping the only
        // completion owner.
        bridge.complete_source(8);
        assert!(has_delivered_claim(binding));

        // A drain attempt fails too, but the token remains for a later stop;
        // the failed drain must not look like a successful retirement.
        assert!(bridge.release_outstanding_claims().is_err());
        assert!(has_delivered_claim(binding));

        // The management owner retries the whole stop: completion still fails,
        // so the retry must report an error again instead of turning the failed
        // first attempt into a successful no-op.
        assert!(bridge.stop().is_err());
        assert!(!bridge.running.load(Ordering::Acquire));
        assert!(has_delivered_claim(binding));
    }

    #[test]
    fn route_publication_requires_a_matching_host_lease() {
        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        let binding = &bridge.bindings[0];
        binding.set_accepting(true);

        // No host lease yet: the claim stays with the platform.
        assert!(binding.publish_from_irq(test_token(test_lease(8))).is_err());

        let lease = test_lease(8);
        binding.set_host(lease).unwrap();
        let other = test_lease(9);
        assert!(binding.publish_from_irq(test_token(other)).is_err());
        assert!(binding.publish_from_irq(test_token(lease)).is_ok());
    }

    #[test]
    fn route_slot_waits_for_readers_and_releases_the_exact_binding() {
        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        let binding = bridge.bindings[0].clone();
        let registration = PhysicalRouteRegistration::install(&binding, 8).unwrap();

        assert!(PHYSICAL_PLIC_ROUTES[8].read().is_some());
        drop(registration);
        assert!(PHYSICAL_PLIC_ROUTES[8].read().is_none());
    }

    #[test]
    fn failed_retirement_keeps_the_installed_route_for_retry() {
        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        let binding = bridge.bindings[0].clone();
        binding.set_host(test_lease(8)).unwrap();
        let registration = PhysicalRouteRegistration::install(&binding, 11).unwrap();
        bridge.registrations.lock_unpoisoned().push(registration);

        // The test platform interface rejects deactivation, so the retirement
        // cannot finish. The route must stay published: clearing it first would
        // leave an enabled physical source whose IRQ can no longer find the
        // binding, turning every retry into a successful-looking no-op. The
        // retained registration also keeps this binding in the owned prefix
        // that the retried retirement may mask.
        assert!(bridge.stop().is_err());
        assert!(PHYSICAL_PLIC_ROUTES[11].read().is_some());

        bridge.registrations.lock_unpoisoned().clear();
        assert!(PHYSICAL_PLIC_ROUTES[11].read().is_none());
    }

    fn test_lease(hwirq: u32) -> HostPlicBinding {
        HostPlicBinding::new(ax_plat::irq::IrqId::new(
            ax_plat::irq::IrqDomainId(2),
            ax_plat::irq::HwIrq(hwirq),
        ))
    }

    fn test_token(lease: HostPlicBinding) -> RiscvPlicClaimToken {
        RiscvPlicClaimToken::new(lease, 1)
    }
}
