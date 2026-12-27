//! Deferred physical external IRQ claims backing guest-owned vPLIC sources.

use std::{
    boxed::Box,
    hint::spin_loop,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering, fence},
    },
    vec::Vec,
};

use ax_plat::irq::{ControllerIrqTrigger, IrqDomainId, IrqError, riscv64_hv};
use ax_std::os::arceos::sync::RawSpinLock;
use riscv_vplic::{PLIC_NUM_SOURCES, VPlicGlobal};

use super::RunKickBinding;
use crate::{
    AxVmError, AxVmResult, ThreadHandle, ax_err, host::task::IrqNotification, sync::MutexExt,
};

const PHYSICAL_IRQ_WORKER_STACK_SIZE: usize = 0x20_000;

#[derive(Debug, PartialEq, Eq)]
enum ClaimState {
    Idle,
    Ingress,
    Active,
    Failed(IrqError),
}

struct SourceState {
    accepting: bool,
    claim: ClaimState,
}

static PHYSICAL_EXTERNAL_ROUTES: [PhysicalRouteSlot; PLIC_NUM_SOURCES] =
    [const { PhysicalRouteSlot::new() }; PLIC_NUM_SOURCES];

pub(super) fn publish_physical_claim_from_irq(source: u32) -> bool {
    let source = source as usize;
    if source == 0 || source >= PLIC_NUM_SOURCES {
        return false;
    }
    PHYSICAL_EXTERNAL_ROUTES[source].with_binding(PhysicalSourceBinding::publish_from_irq)
}

pub(super) struct PhysicalIrqBridge {
    shared: Arc<PhysicalBridgeShared>,
    bindings: Box<[Arc<PhysicalSourceBinding>]>,
    sources: Box<[(u32, Option<ControllerIrqTrigger>)]>,
    domain: Option<IrqDomainId>,
    target_cpu: usize,
    registrations: Mutex<Vec<PhysicalRouteRegistration>>,
    worker: Mutex<Option<ThreadHandle>>,
    running: AtomicBool,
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
        let mut sources = Vec::with_capacity(routes.len());
        let mut domain = None;
        for route in routes {
            let source = route.source as usize;
            if source == 0 || source >= PLIC_NUM_SOURCES {
                return ax_err!(
                    InvalidInput,
                    std::format!(
                        "RISC-V physical external IRQ source {} is outside 1..{PLIC_NUM_SOURCES}",
                        route.source
                    )
                );
            }
            if bindings
                .iter()
                .any(|binding: &Arc<PhysicalSourceBinding>| binding.source == source)
            {
                return ax_err!(
                    AlreadyExists,
                    std::format!(
                        "RISC-V physical external IRQ source {source} is configured twice"
                    )
                );
            }
            let irq = riscv64_hv::resolve_guest_external_irq(route.host_controller, route.source)
                .map_err(|error| {
                AxVmError::invalid_config(std::format!(
                    "host DTB interrupt controller phandle {:#x}, source {} cannot be forwarded \
                     by the active supervisor IRQ controller: {error}",
                    route.host_controller,
                    route.source
                ))
            })?;
            if irq.hwirq.0 != route.source || domain.is_some_and(|id| id != irq.domain) {
                return Err(AxVmError::invalid_config(
                    "physical IRQ requires a single domain and identity source mapping",
                ));
            }
            domain = Some(irq.domain);
            bindings.push(Arc::new(PhysicalSourceBinding {
                source,
                shared: shared.clone(),
                state: RawSpinLock::new(SourceState {
                    accepting: false,
                    claim: ClaimState::Idle,
                }),
            }));
            sources.push((route.source, route.controller_trigger));
        }
        Ok(Arc::new(Self {
            shared,
            bindings: bindings.into_boxed_slice(),
            sources: sources.into_boxed_slice(),
            domain,
            target_cpu,
            registrations: Mutex::new(Vec::new()),
            worker: Mutex::new(None),
            running: AtomicBool::new(false),
        }))
    }

    pub(super) fn start(self: &Arc<Self>) -> AxVmResult {
        let Some(domain) = self.domain else {
            return Ok(());
        };
        if self.running.swap(true, Ordering::AcqRel) {
            return self.check_retirement();
        }
        if let Err(error) = self.start_worker() {
            self.running.store(false, Ordering::Release);
            return Err(error);
        }
        if let Err(error) = self.install_and_activate_routes(domain) {
            return match self.rollback_start() {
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
        let Some(domain) = self.domain else {
            return Ok(());
        };
        if !self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        self.check_retirement()?;
        self.close_ingress();

        let mut first_error = None;
        for binding in &self.bindings {
            if let Err(error) =
                riscv64_hv::deactivate_guest_external_source(domain, binding.source as u32)
                && first_error.is_none()
            {
                first_error = Some(AxVmError::interrupt(
                    "deactivate RISC-V guest external IRQ source",
                    std::format!("{error:?}"),
                ));
            }
        }
        self.stop_worker()?;
        if let Some(error) = first_error {
            return Err(error);
        }
        // Admission is closed. Let publishers already inside the route finish
        // before draining. Removal synchronizes again with late rejections.
        for registration in self.registrations.lock_unpoisoned().iter() {
            PHYSICAL_EXTERNAL_ROUTES[registration.source].wait_for_readers();
        }
        self.release_outstanding_claims()?;
        self.finish_stop();
        Ok(())
    }

    // The lifecycle owner serializes start and stop. A failed join consumes
    // its handle, so a second stop cannot prove quiescence. Keep the closed
    // run and reservations until reset instead of releasing them on retry.
    fn check_retirement(&self) -> AxVmResult {
        if self.shared.stopping.load(Ordering::Acquire) {
            return Err(AxVmError::interrupt(
                "retire RISC-V physical IRQ bridge",
                "previous teardown failed; retained until host reset",
            ));
        }
        Ok(())
    }

    fn close_ingress(&self) {
        self.shared.stopping.store(true, Ordering::Release);
        for binding in &self.bindings {
            binding.state.lock_irqsave().accepting = false;
        }
    }

    fn finish_stop(&self) {
        self.registrations.lock_unpoisoned().clear();
        self.running.store(false, Ordering::Release);
    }

    pub(super) fn complete_source(&self, source: usize) -> Result<(), IrqError> {
        if let Some(binding) = self
            .bindings
            .iter()
            .find(|binding| binding.source == source)
        {
            binding.complete_active()?;
        }
        Ok(())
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

    fn install_and_activate_routes(&self, domain: IrqDomainId) -> AxVmResult {
        {
            let mut registrations = self.registrations.lock_unpoisoned();
            for binding in &self.bindings {
                registrations.push(PhysicalRouteRegistration::install(binding)?);
            }
        }

        for binding in &self.bindings {
            binding.state.lock_irqsave().accepting = true;
        }
        riscv64_hv::activate_guest_external_sources(domain, &self.sources, self.target_cpu).map_err(
            |error| {
                AxVmError::interrupt(
                    "activate RISC-V guest external IRQs",
                    std::format!("{error:?}"),
                )
            },
        )
    }

    fn rollback_start(&self) -> AxVmResult {
        self.check_retirement()?;
        self.close_ingress();
        self.stop_worker()?;
        // Activation validates the entire batch before enabling any source.
        // A registration conflict may belong to a different, running VM.
        self.finish_stop();
        Ok(())
    }

    fn stop_worker(&self) -> AxVmResult {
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

    fn release_outstanding_claims(&self) -> AxVmResult {
        for binding in &self.bindings {
            binding.drain_retired().map_err(|error| {
                AxVmError::interrupt(
                    "drain retained external IRQ",
                    std::format!("source {}: {error:?}", binding.source),
                )
            })?;
            binding
                .shared
                .vplic
                .clear_pending(binding.source)
                .map_err(|error| AxVmError::interrupt("clear retired vPLIC source", error))?;
        }
        Ok(())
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
                "VM[{}] physical external IRQ bridge dropped while active",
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
    source: usize,
    shared: Arc<PhysicalBridgeShared>,
    // Lock order: binding -> physical slot -> controller. The ISR releases
    // both lower locks before entering this gate. Never inject or kick here.
    state: RawSpinLock<SourceState>,
}

impl PhysicalSourceBinding {
    fn publish_from_irq(&self) -> bool {
        {
            let mut state = self.state.lock_irqsave();
            if !state.accepting || state.claim != ClaimState::Idle {
                return false;
            }
            state.claim = ClaimState::Ingress;
        }
        self.shared.notify.notify();
        true
    }

    fn complete_active(&self) -> Result<(), IrqError> {
        let mut state = self.state.lock_irqsave();
        match state.claim {
            ClaimState::Active => self.finish_claim(&mut state),
            ClaimState::Failed(error) => Err(error),
            ClaimState::Idle | ClaimState::Ingress => Ok(()),
        }
    }

    fn finish_claim(&self, state: &mut SourceState) -> Result<(), IrqError> {
        match riscv64_hv::complete_guest_external_source(self.source as u32) {
            Ok(()) => {
                state.claim = ClaimState::Idle;
                Ok(())
            }
            Err(error) => {
                state.accepting = false;
                state.claim = ClaimState::Failed(error);
                Err(error)
            }
        }
    }

    fn drain_retired(&self) -> Result<(), IrqError> {
        let mut state = self.state.lock_irqsave();
        if state.claim == ClaimState::Idle {
            // A publication rejected during stop can still own a failed
            // completion in the platform slot.
            return match riscv64_hv::complete_guest_external_source(self.source as u32) {
                Err(IrqError::NotFound) => Ok(()),
                result => result,
            };
        }
        self.finish_claim(&mut state)
    }

    fn drain_ingress(&self) {
        {
            let mut state = self.state.lock_irqsave();
            if !state.accepting || state.claim != ClaimState::Ingress {
                return;
            }
            state.claim = ClaimState::Active;
        }
        // One retained hardware claim makes the virtual source pending once.
        // The physical controller owns level resampling after guest completion.
        // Holding the virtual line high would let another vCPU reclaim it in
        // the window between virtual completion and physical resampling.
        if let Err(error) = self.shared.vplic.set_pending(self.source) {
            if let Err(completion) = self.complete_active() {
                error!("failed to roll back source {}: {completion:?}", self.source);
            }
            warn!(
                "VM[{}] failed to publish physical external IRQ source {} into vPLIC: {error}",
                self.shared.vm_id, self.source
            );
            return;
        }
        for vcpu_id in 0..self.shared.vcpu_count {
            // The vPLIC pending state is visible before this task-context wake.
            if let Err(error) = self.shared.kick.kick(vcpu_id) {
                warn!(
                    "VM[{}] failed to wake vCPU {vcpu_id} for physical external IRQ source {}: \
                     {error:?}",
                    self.shared.vm_id, self.source
                );
            }
        }
    }
}

// Admission and retirement must share a fence order across the independent
// pointer and reader-count atomics. The model below uses this same ordering.
const ROUTE_LIFETIME_FENCE: Ordering = Ordering::SeqCst;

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

    fn wait_for_readers(&self) {
        while self.readers.load(Ordering::Acquire) != 0 {
            spin_loop();
        }
    }

    fn with_binding(&self, publish: impl FnOnce(&PhysicalSourceBinding) -> bool) -> bool {
        self.readers.fetch_add(1, Ordering::Acquire);
        fence(ROUTE_LIFETIME_FENCE);
        let binding = self.binding.load(Ordering::Acquire);
        let published = if binding.is_null() {
            false
        } else {
            // SAFETY: seeing the old pointer orders our fence before retirement's
            // fence. Missing our still-active pin would require the opposite
            // fence order, so removal must wait until this borrow has ended.
            publish(unsafe { &*binding })
        };
        self.readers.fetch_sub(1, Ordering::Release);
        published
    }
}

struct PhysicalRouteRegistration {
    source: usize,
    binding: usize,
}

impl PhysicalRouteRegistration {
    fn install(binding: &Arc<PhysicalSourceBinding>) -> AxVmResult<Self> {
        let source = binding.source;
        let raw = Arc::into_raw(binding.clone()) as *mut PhysicalSourceBinding;
        if PHYSICAL_EXTERNAL_ROUTES[source]
            .binding
            .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: this raw pointer came from `Arc::into_raw` above and was
            // not published because the compare-exchange failed.
            drop(unsafe { Arc::from_raw(raw) });
            return Err(AxVmError::resource_conflict(
                "RISC-V physical external IRQ route",
                std::format!("source {source} is already assigned to another VM"),
            ));
        }
        Ok(Self {
            source,
            binding: raw as usize,
        })
    }
}

impl Drop for PhysicalRouteRegistration {
    fn drop(&mut self) {
        let route = &PHYSICAL_EXTERNAL_ROUTES[self.source];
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
                "RISC-V physical external IRQ route {} changed before its owner released it",
                self.source
            );
            return;
        }
        fence(ROUTE_LIFETIME_FENCE);
        route.wait_for_readers();
        // SAFETY: installation transferred exactly one strong reference into
        // this route. The pointer is now unpublished and all readers exited.
        drop(unsafe { Arc::from_raw(expected) });
    }
}

#[cfg(test)]
mod tests {
    use axvm_types::{GuestPhysAddr, InterruptTriggerMode};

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
            &[crate::config::PassthroughInterrupt {
                source: 8,
                host_controller: 1,
                trigger,
                controller_trigger: None,
            }],
            0,
        )
        .unwrap()
    }

    #[test]
    fn hard_irq_publication_defers_to_the_worker_and_delivers_each_claim_once() {
        use axvm_types::AccessWidth;

        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        let binding = &bridge.bindings[0];
        binding.state.lock_irqsave().accepting = true;

        assert!(binding.publish_from_irq());
        assert!(!bridge.shared.vplic.is_pending(8).unwrap());
        assert_eq!(binding.state.lock_irqsave().claim, ClaimState::Ingress);

        bridge.drain_ingress_for_test();
        assert!(bridge.shared.vplic.is_pending(8).unwrap());
        assert_eq!(binding.state.lock_irqsave().claim, ClaimState::Active);

        let vplic = &bridge.shared.vplic;
        let base = 0x0c00_0000usize;
        vplic
            .write_register((base + 8 * 4).into(), AccessWidth::Dword, 1)
            .unwrap();
        vplic
            .write_register((base + 0x2000).into(), AccessWidth::Dword, 1 << 8)
            .unwrap();
        vplic
            .write_register((base + 0x2080).into(), AccessWidth::Dword, 1 << 8)
            .unwrap();
        let claim = (base + 0x20_0004).into();
        let other_claim = (base + 0x20_1004).into();
        assert_eq!(vplic.read_register(claim, AccessWidth::Dword).unwrap(), 8);
        vplic
            .write_register_with_completion(claim, AccessWidth::Dword, 8)
            .unwrap()
            .unwrap();
        // Another vCPU can claim here, before the first reaches host completion.
        assert_eq!(
            vplic
                .read_register(other_claim, AccessWidth::Dword)
                .unwrap(),
            0
        );
    }

    #[cfg(feature = "host-test")]
    #[test]
    fn failed_eoi_keeps_the_claim_and_closes_ingress() {
        let bridge = bridge(InterruptTriggerMode::EdgeTriggered);
        let binding = &bridge.bindings[0];
        binding.state.lock_irqsave().accepting = true;
        assert!(binding.publish_from_irq());
        bridge.complete_source(8).unwrap();
        bridge.drain_ingress_for_test();
        assert_eq!(bridge.complete_source(8), Err(IrqError::Controller));
        assert_eq!(bridge.complete_source(8), Err(IrqError::Controller));
        assert!(!binding.publish_from_irq());
        assert_eq!(binding.drain_retired(), Err(IrqError::Controller));
    }

    #[cfg(feature = "host-test")]
    #[test]
    fn failed_retirement_keeps_the_bridge_closed_until_reset() {
        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        bridge.running.store(true, Ordering::Release);
        // The host-test platform cannot confirm hardware retirement.
        assert!(bridge.stop().is_err());
        assert!(bridge.stop().is_err());
        assert!(bridge.start().is_err());
        assert!(!bridge.bindings[0].publish_from_irq());
    }

    #[test]
    fn route_slot_waits_for_readers_and_releases_the_exact_binding() {
        // Model the publication protocol separately from the actual Arc/drop
        // checks below: native scheduling cannot expose every weak-memory read.
        loom::model(|| {
            use loom::sync::atomic::{AtomicBool, AtomicUsize};

            struct Route {
                published: AtomicBool,
                readers: AtomicUsize,
                reclaimed: AtomicBool,
            }

            let route = loom::sync::Arc::new(Route {
                published: AtomicBool::new(true),
                readers: AtomicUsize::new(0),
                reclaimed: AtomicBool::new(false),
            });
            let reader_route = route.clone();
            let reader = loom::thread::spawn(move || {
                reader_route.readers.fetch_add(1, Ordering::Acquire);
                loom::sync::atomic::fence(ROUTE_LIFETIME_FENCE);
                if reader_route.published.load(Ordering::Acquire) {
                    assert!(
                        !reader_route.reclaimed.load(Ordering::Relaxed),
                        "route reclaimed while its binding is still borrowed"
                    );
                }
                reader_route.readers.fetch_sub(1, Ordering::Release);
            });

            route.published.swap(false, Ordering::AcqRel);
            loom::sync::atomic::fence(ROUTE_LIFETIME_FENCE);
            // A nonzero count postpones reclamation; no fair spinning is needed
            // to model the safety of deciding that all readers have exited.
            if route.readers.load(Ordering::Acquire) == 0 {
                route.reclaimed.store(true, Ordering::Relaxed);
            }
            reader.join().unwrap();
        });

        let bridge = bridge(InterruptTriggerMode::LevelTriggered);
        let binding = bridge.bindings[0].clone();
        binding.state.lock_irqsave().accepting = true;
        let registration = PhysicalRouteRegistration::install(&binding).unwrap();
        let weak = Arc::downgrade(&binding);
        let expected = Arc::as_ptr(&binding) as usize;
        // Leave only the registration-owned Arc: a borrowed callback must not
        // depend on the bridge or an extra test reference keeping it alive.
        drop(binding);
        drop(bridge);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (removed_tx, removed_rx) = std::sync::mpsc::channel();
        let route = &PHYSICAL_EXTERNAL_ROUTES[8];
        let reader = std::thread::spawn(move || {
            route.with_binding(|binding| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                binding as *const _ as usize == expected && binding.publish_from_irq()
            })
        });
        entered_rx.recv().unwrap();
        let remover = std::thread::spawn(move || {
            drop(registration);
            removed_tx.send(()).unwrap();
        });
        // Observe unpublication before checking the outstanding borrow; no
        // scheduling delay is used as evidence that retirement has started.
        while !route.binding.load(Ordering::Acquire).is_null() {
            std::thread::yield_now();
        }
        let waiting = matches!(
            removed_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        let binding_retained = weak.strong_count() == 1;
        let still_published = route.with_binding(PhysicalSourceBinding::publish_from_irq);
        // Unblock and join both threads before asserting, so a failed assertion
        // cannot strand the callback while teardown waits for it.
        release_tx.send(()).unwrap();
        let published = reader.join().unwrap();
        remover.join().unwrap();
        assert!(waiting);
        assert!(binding_retained);
        assert!(!still_published);
        assert!(published);
        assert!(weak.upgrade().is_none());
    }
}
