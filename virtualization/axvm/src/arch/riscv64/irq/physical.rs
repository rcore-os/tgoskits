//! Deferred physical external IRQ claims backing guest-owned vPLIC sources.

use std::{
    boxed::Box,
    hint::spin_loop,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering, fence},
    },
    vec::Vec,
};

use ax_plat::irq::{ControllerIrqTrigger, IrqDomainId, riscv64_hv};
use riscv_vplic::{PLIC_NUM_SOURCES, VPlicGlobal};

use super::RunKickBinding;
use crate::{
    AxVmError, AxVmResult, ThreadHandle, ax_err, host::task::IrqNotification, sync::MutexExt,
};

const PHYSICAL_IRQ_WORKER_STACK_SIZE: usize = 0x20_000;
const CLAIM_IDLE: u8 = 0;
const CLAIM_INGRESS: u8 = 1;
const CLAIM_ACTIVE: u8 = 2;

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
            domain = Some(irq.domain);
            bindings.push(Arc::new(PhysicalSourceBinding {
                source,
                shared: shared.clone(),
                accepting: AtomicBool::new(false),
                claim_state: AtomicU8::new(CLAIM_IDLE),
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
            return Ok(());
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
        if !self.running.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        for binding in &self.bindings {
            binding.accepting.store(false, Ordering::Release);
        }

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
        self.registrations.lock_unpoisoned().clear();
        if let Err(error) = self.stop_worker()
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        self.release_outstanding_claims();

        first_error.map_or(Ok(()), Err)
    }

    pub(super) fn complete_source(&self, source: usize) {
        let Some(binding) = self
            .bindings
            .iter()
            .find(|binding| binding.source == source)
        else {
            return;
        };
        if binding
            .claim_state
            .compare_exchange(
                CLAIM_ACTIVE,
                CLAIM_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        if !ax_plat::irq::riscv64_hv::complete_guest_external_source(source as u32) {
            warn!(
                "VM[{}] completed physical external IRQ source {source} without a retained host \
                 claim",
                self.shared.vm_id
            );
        }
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
            binding.accepting.store(true, Ordering::Release);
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
        for binding in &self.bindings {
            binding.accepting.store(false, Ordering::Release);
        }
        self.registrations.lock_unpoisoned().clear();
        let stop_result = self.stop_worker();
        self.release_outstanding_claims();
        self.running.store(false, Ordering::Release);
        stop_result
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

    fn release_outstanding_claims(&self) {
        for binding in &self.bindings {
            let previous = binding.claim_state.swap(CLAIM_IDLE, Ordering::AcqRel);
            if previous == CLAIM_IDLE {
                continue;
            }
            binding.clear_virtual_input();
            if !ax_plat::irq::riscv64_hv::complete_guest_external_source(binding.source as u32) {
                trace!(
                    "VM[{}] found no retained host claim while releasing PLIC source {}",
                    self.shared.vm_id, binding.source
                );
            }
        }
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
    accepting: AtomicBool,
    claim_state: AtomicU8,
}

impl PhysicalSourceBinding {
    fn publish_from_irq(&self) -> bool {
        if !self.accepting.load(Ordering::Acquire)
            || self
                .claim_state
                .compare_exchange(
                    CLAIM_IDLE,
                    CLAIM_INGRESS,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
        {
            return false;
        }
        self.shared.notify.notify();
        true
    }

    fn drain_ingress(&self) {
        if self
            .claim_state
            .compare_exchange(
                CLAIM_INGRESS,
                CLAIM_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        // One retained hardware claim makes the virtual source pending once.
        // The physical controller owns level resampling after guest completion.
        // Holding the virtual line high would let another vCPU reclaim it in
        // the window between virtual completion and physical resampling.
        if let Err(error) = self.shared.vplic.set_pending(self.source) {
            self.claim_state.store(CLAIM_IDLE, Ordering::Release);
            let _ = ax_plat::irq::riscv64_hv::complete_guest_external_source(self.source as u32);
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

    fn clear_virtual_input(&self) {
        if let Err(error) = self.shared.vplic.clear_pending(self.source) {
            warn!(
                "VM[{}] failed to clear physical external IRQ source {} during teardown: {error}",
                self.shared.vm_id, self.source
            );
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
        binding.accepting.store(true, Ordering::Release);

        assert!(binding.publish_from_irq());
        assert!(!bridge.shared.vplic.is_pending(8).unwrap());
        assert_eq!(binding.claim_state.load(Ordering::Acquire), CLAIM_INGRESS);

        bridge.drain_ingress_for_test();
        assert!(bridge.shared.vplic.is_pending(8).unwrap());
        assert_eq!(binding.claim_state.load(Ordering::Acquire), CLAIM_ACTIVE);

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
        binding.accepting.store(true, Ordering::Release);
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
