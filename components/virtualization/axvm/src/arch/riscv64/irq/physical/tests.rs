//! Use the real claim slot, ingress, run lifecycle and guest MMIO. The host
//! fixture supplies controller failures and lets each test schedule delivery.

use std::{
    sync::{atomic::AtomicUsize, mpsc},
    thread,
    time::Duration,
};

use ax_irq::{
    CpuMask, HwIrq, IrqAffinity, IrqDomainId, IrqId, IrqLineState,
    riscv64_hv::{
        ClaimCompletionError, ExternalClaimToken as Token, GuestIrqControl, HostClaimSlot,
        HostSlotLease, RiscvHvIrqIf, publish_physical_external_claim,
    },
};
use axdevice_base::{
    AccessWidth::Dword, BusKind, Device, DeviceAccess, DeviceError, DeviceId, DeviceResult,
    DeviceVcpuId, NoopDeviceContext,
};
use axvm_types::{GuestPhysAddr, InterruptTriggerMode};
use riscv_vplic::*;

use super::{
    super::{Controller, RiscvIrqDevice, RiscvIrqRuntime},
    *,
};

const BASE: usize = 0x0c00_0000;
const CLAIM: usize =
    PLIC_CONTEXT_CTRL_OFFSET + PLIC_CONTEXT_STRIDE + PLIC_CONTEXT_CLAIM_COMPLETE_OFFSET;

struct Claim {
    id: usize,
    pause: Option<Pause>,
}

#[derive(Debug, Eq, PartialEq)]
enum Step {
    Paused,
    Returned,
}

struct Pause {
    controller: thread::ThreadId,
    reached: mpsc::Sender<Step>,
    resume: mpsc::Receiver<()>,
}

impl Pause {
    fn new() -> (Self, mpsc::Receiver<Step>, mpsc::Sender<()>) {
        let (reached, receiver) = mpsc::channel();
        let (sender, resume) = mpsc::channel();
        (
            Self {
                controller: thread::current().id(),
                reached,
                resume,
            },
            receiver,
            sender,
        )
    }

    fn wait(self) {
        // Unwinding the test closes both channels. Never panic in the
        // platform ABI when the fixture drains that claim during teardown.
        if thread::current().id() == self.controller {
            // A premature synchronous completion would otherwise block
            // the controller on its own token. Report it as an early return.
            let _ = self.reached.send(Step::Returned);
        } else if self.reached.send(Step::Paused).is_ok() {
            // Only the controller may end the pause, even on a slow host.
            let _ = self.resume.recv();
        }
    }
}

// Each test owns distinct source numbers so parallel execution cannot share
// failures, route slots or counters with another test.
static LINES: [Line; 32] = [const { Line::new() }; 32];

struct Line {
    slot: HostClaimSlot<Claim>,
    binds: AtomicUsize,
    enables: AtomicUsize,
    syncs: AtomicUsize,
    fail_sync: AtomicBool,
    fail_enable: AtomicBool,
    fail_mask: AtomicBool,
    fail_complete: AtomicBool,
    fail_release: AtomicBool,
    enabled: AtomicBool,
    masks: AtomicUsize,
    completed: Mutex<Vec<usize>>,
}

impl Line {
    const fn new() -> Self {
        Self {
            slot: HostClaimSlot::new(),
            binds: AtomicUsize::new(0),
            enables: AtomicUsize::new(0),
            syncs: AtomicUsize::new(0),
            fail_sync: AtomicBool::new(false),
            fail_enable: AtomicBool::new(false),
            fail_mask: AtomicBool::new(false),
            fail_complete: AtomicBool::new(false),
            fail_release: AtomicBool::new(false),
            enabled: AtomicBool::new(false),
            masks: AtomicUsize::new(0),
            completed: Mutex::new(Vec::new()),
        }
    }
}

struct Platform;

fn initialize_platform() {
    ax_percpu::initialize_host_test_cpu();
    ax_irq::host::install(&Platform);
    ax_irq::cpu_online(0).unwrap();
}

fn line(id: IrqId) -> &'static Line {
    &LINES[id.hwirq.0 as usize]
}

impl ax_irq::host::Controller for Platform {
    fn reachable_cpus(&self, _irq: IrqId) -> Result<CpuMask, IrqError> {
        Ok(CpuMask::from_cpu(CpuId(0)))
    }

    fn global_state(&self, irq: IrqId) -> Result<IrqLineState, IrqError> {
        Ok(IrqLineState {
            affinity: IrqAffinity::Fixed(CpuId(0)),
            enabled: line(irq).enabled.load(Ordering::Acquire),
        })
    }

    fn synchronize_entry(&self, irq: IrqId, cpu: CpuId) -> Result<(), IrqError> {
        let line = line(irq);
        line.syncs.fetch_add(1, Ordering::Relaxed);
        if cpu != CpuId(0) || line.enabled.load(Ordering::Acquire) {
            return Err(IrqError::Controller);
        }
        if line.fail_sync.load(Ordering::Acquire) {
            return Err(IrqError::Timeout);
        }
        Ok(())
    }
}

#[ax_plat::impl_plat_interface]
impl RiscvHvIrqIf for Platform {
    fn resolve_guest_external_irq(controller: u32, source: u32) -> Result<IrqId, IrqError> {
        if controller != 1 {
            return Err(IrqError::Unsupported);
        }
        match source {
            0 | 32.. => Err(IrqError::InvalidIrq),
            31 => Err(IrqError::Unsupported),
            30 => Ok(IrqId::new(IrqDomainId(4), HwIrq(source))),
            _ => Ok(IrqId::new(IrqDomainId(3), HwIrq(source))),
        }
    }

    fn validate_guest_irq(route: IrqTranslation, _usage: GuestIrqUse) -> Result<(), IrqError> {
        if resolve_guest_external_irq(1, route.id.hwirq.0)? != route.id {
            return Err(IrqError::InvalidIrq);
        }
        Ok(())
    }

    fn bind_guest_irq_slot(control: &GuestIrqControl<'_>) -> Result<HostSlotLease, IrqError> {
        let id = control.routes()[0].id;
        line(id).binds.fetch_add(1, Ordering::Relaxed);
        line(id).slot.acquire(id, control.receiver())
    }

    fn activate_guest_irqs(control: &GuestIrqControl<'_>) -> Result<(), IrqError> {
        for route in control.routes() {
            let line = line(route.id);
            line.enables.fetch_add(1, Ordering::Relaxed);
            line.enabled.store(true, Ordering::Release);
            if line.fail_enable.load(Ordering::Acquire) {
                return Err(IrqError::Controller);
            }
        }
        Ok(())
    }

    fn mask_guest_irq(control: &GuestIrqControl<'_>) -> Result<(), IrqError> {
        let line = line(control.routes()[0].id);
        line.masks.fetch_add(1, Ordering::Relaxed);
        if line.fail_mask.load(Ordering::Acquire) {
            return Err(IrqError::Controller);
        }
        line.enabled.store(false, Ordering::Release);
        Ok(())
    }

    fn unbind_guest_irq_slot(
        control: &GuestIrqControl<'_>,
        lease: &mut HostSlotLease,
    ) -> Result<(), IrqError> {
        let line = line(control.routes()[0].id);
        line.slot.finish_returned(lease.binding(), |_| Ok(()))?;
        if line.fail_release.load(Ordering::Acquire) {
            return Err(IrqError::Controller);
        }
        line.slot.release(lease)
    }

    fn valid_guest_external_claim(token: &Token) -> bool {
        LINES[token.irq().hwirq.0 as usize].slot.owns(token)
    }

    fn complete_guest_external_claim(
        token: Token,
        publish_idle: &mut (dyn FnMut() + Send),
    ) -> Result<(), ClaimCompletionError> {
        let line = &LINES[token.irq().hwirq.0 as usize];
        line.slot.complete_claim(token, |mut claim| {
            if let Some(pause) = claim.pause.take() {
                pause.wait();
            }
            if line.fail_complete.load(Ordering::Acquire) {
                return Err(claim);
            }
            line.completed.lock().unwrap().push(claim.id);
            Ok(())
        })?;
        publish_idle();
        Ok(())
    }
}

// The musl runner has no ArceOS scheduler. The tests call the production
// worker body explicitly, including with a barrier inside the guest call.
pub(super) struct Worker;

impl Worker {
    pub(super) fn start(_: Arc<RunInputs>) -> AxVmResult<Self> {
        Ok(Self)
    }

    pub(super) fn stop(&mut self, _: &RunInputs) -> AxVmResult {
        Ok(())
    }
}

fn runtime(sources: &[u32]) -> AxVmResult<Arc<RiscvIrqRuntime>> {
    initialize_platform();
    let vplic = Arc::new(VPlicGlobal::new(GuestPhysAddr::from(BASE), Some(0x60_0000), 2).unwrap());
    let mappings = sources
        .iter()
        .map(|&source| PassthroughInterrupt {
            host_controller: 1,
            controller_trigger: None,
            source,
            trigger: InterruptTriggerMode::LevelTriggered,
        })
        .collect::<Vec<_>>();
    RiscvIrqRuntime::new(
        7,
        1,
        Controller::Plic(vplic),
        resolve_mappings(&mappings, GuestIrqUse::InterruptOnly)?,
        0,
    )
}

fn inputs(bridge: &PhysicalIrqBridge) -> Arc<RunInputs> {
    match &*bridge.lifecycle.lock_unpoisoned() {
        Lifecycle::Running(run) => run.inputs.clone(),
        _ => panic!("no live run"),
    }
}

fn start(source: usize) -> RiscvIrqDevice {
    let runtime = runtime(&[source as u32]).unwrap();
    let device = RiscvIrqDevice { runtime };
    device.runtime.physical.as_ref().unwrap().start().unwrap();
    write(&device, source * 4, 1).unwrap();
    write(
        &device,
        PLIC_ENABLE_OFFSET + PLIC_ENABLE_STRIDE,
        1 << source,
    )
    .unwrap();
    device
}

fn issue(source: usize, id: usize, pause: Option<Pause>) -> Token {
    let irq = resolve_guest_external_irq(1, source as u32).unwrap();
    LINES[source]
        .slot
        .issue_claim(irq, Claim { id, pause })
        .unwrap_or_else(|_| panic!("no free slot for {irq:?}"))
}

fn access(offset: usize) -> DeviceAccess {
    DeviceAccess::new(
        DeviceVcpuId::new(0),
        BusKind::Mmio,
        (BASE + offset) as u64,
        Dword,
    )
}

fn claim(device: &RiscvIrqDevice) -> u64 {
    device
        .read(
            &access(CLAIM),
            &mut NoopDeviceContext::new(DeviceId::new(0)),
        )
        .unwrap()
}

fn write(device: &RiscvIrqDevice, offset: usize, value: u64) -> DeviceResult {
    device.write(
        &access(offset),
        value,
        &mut NoopDeviceContext::new(DeviceId::new(0)),
    )
}

#[test]
fn one_host_level_claim_cannot_be_claimed_again_before_host_completion() {
    let device = start(8);
    let bridge = device.runtime.physical.as_ref().unwrap();
    let Controller::Plic(vplic) = &device.runtime.controller else {
        unreachable!()
    };
    let port = device.runtime.delivery_port();
    publish_physical_external_claim(issue(8, 1, None)).unwrap();
    assert!(!vplic.is_pending(8).unwrap());
    inputs(bridge).inject_pending();
    assert!(port.vcpu_has_deliverable_irq(0).unwrap());
    assert_eq!(claim(&device), 8);
    assert!(!port.vcpu_has_deliverable_irq(0).unwrap());
    // Observe the exact window after virtual completion and before the
    // physical owner receives its EOI.
    let cc = GuestPhysAddr::from(BASE + CLAIM);
    assert!(
        vplic
            .write_register_with_completion(cc, Dword, 8)
            .unwrap()
            .is_some()
    );
    assert_eq!(vplic.read_register(cc, Dword).unwrap(), 0);
    bridge.complete_source(8).unwrap();

    publish_physical_external_claim(issue(8, 2, None)).unwrap();
    inputs(bridge).inject_pending();
    assert!(port.vcpu_has_deliverable_irq(0).unwrap());
    assert_eq!(claim(&device), 8);
    assert!(!port.vcpu_has_deliverable_irq(0).unwrap());
    bridge.stop().unwrap();
    bridge.start().unwrap();
    publish_physical_external_claim(issue(8, 3, None)).unwrap();
    inputs(bridge).inject_pending();
    assert!(port.vcpu_has_deliverable_irq(0).unwrap());
    assert_eq!(claim(&device), 8);
    assert!(!port.vcpu_has_deliverable_irq(0).unwrap());
    write(&device, CLAIM, 8).unwrap();
    bridge.stop().unwrap();
    assert_eq!(*LINES[8].completed.lock().unwrap(), [1, 2, 3]);
}

#[test]
fn physical_input_cannot_be_reused_by_a_virtual_producer() {
    use axdevice_base::{ControllerInputId, InterruptControllerId};

    use crate::{
        RunId, VmKey,
        irq::model::{
            InterruptControllerEndpoint, InterruptControllerOwner, InterruptSourceId, SourceEvent,
        },
        services::RunSignals,
    };

    let runtime = runtime(&[17]).unwrap();
    let signals = RunSignals::new(RunId::new(VmKey::new(7, 1), 1), 1).unwrap();
    runtime.activate(signals.clone()).unwrap();
    assert!(
        runtime
            .wired_input(
                ControllerInputId::new(17),
                InterruptTriggerMode::EdgeTriggered
            )
            .is_err()
    );
    let pulse = SourceEvent::Pulse {
        epoch: signals.epoch(),
        source: InterruptSourceId::new(InterruptControllerId::new(0), 17, None),
    };
    assert!(runtime.submit(pulse).is_err());
    assert!(runtime.apply_source(pulse).is_err());
    assert!(!runtime.controller.is_pending(17).unwrap());
    runtime.deactivate().unwrap();
}

#[test]
fn failed_mask_keeps_stop_retryable() {
    let device = start(9);
    let bridge = device.runtime.physical.as_ref().unwrap();
    let line = &LINES[9];
    publish_physical_external_claim(issue(9, 91, None)).unwrap();
    line.fail_mask.store(true, Ordering::Release);
    assert!(bridge.stop().is_err());
    assert!(bridge.stop().is_err(), "failed mask lost its lease");
    assert!(bridge.start().is_err());
    assert!(line.completed.lock().unwrap().is_empty());
    line.fail_mask.store(false, Ordering::Release);
    bridge.stop().unwrap();
    assert_eq!(*line.completed.lock().unwrap(), [91]);
}

#[test]
fn eoi_during_injection_is_retained_by_the_worker() {
    let device = start(10);
    let bridge = device.runtime.physical.as_ref().unwrap();
    let run = inputs(bridge);
    let (injecting, pending, resume_injection) = Pause::new();
    let (completing, active, resume_completion) = Pause::new();
    let returned = completing.reached.clone();
    publish_physical_external_claim(issue(10, 21, Some(completing))).unwrap();
    let worker = thread::spawn(move || {
        let result = route(10).inject(&run, || {
            run.guest.inject(10)?;
            injecting.wait();
            Ok(())
        });
        let _ = returned.send(Step::Returned);
        result
    });
    assert_eq!(
        pending.recv_timeout(Duration::from_secs(5)).unwrap(),
        Step::Paused
    );
    assert_eq!(claim(&device), 10);
    write(&device, CLAIM, 10).unwrap();
    write(&device, CLAIM, 10).unwrap();
    assert!(bridge.stop().is_err());
    assert!(LINES[10].completed.lock().unwrap().is_empty());
    resume_injection.send(()).unwrap();
    assert_eq!(
        active.recv_timeout(Duration::from_secs(5)).unwrap(),
        Step::Paused,
        "worker lost the guest EOI"
    );
    assert!(bridge.stop().is_err());
    assert!(bridge.start().is_err());
    resume_completion.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(*LINES[10].completed.lock().unwrap(), [21]);
    bridge.stop().unwrap();
}

#[test]
fn failed_eoi_reports_the_backend_error_and_preserves_the_claim_for_stop() {
    let device = start(11);
    let bridge = device.runtime.physical.as_ref().unwrap();
    let line = &LINES[11];
    publish_physical_external_claim(issue(11, 44, None)).unwrap();
    inputs(bridge).inject_pending();
    assert_eq!(claim(&device), 11);
    line.fail_complete.store(true, Ordering::Release);
    assert!(matches!(
        write(&device, CLAIM, 11),
        Err(DeviceError::Backend { .. })
    ));
    assert!(bridge.stop().is_err());
    assert!(bridge.start().is_err());
    assert!(line.completed.lock().unwrap().is_empty());
    line.fail_complete.store(false, Ordering::Release);
    bridge.stop().unwrap();
    assert_eq!(*line.completed.lock().unwrap(), [44]);
    assert_eq!(line.masks.load(Ordering::Relaxed), 1);
}

#[test]
fn partial_start_rolls_back_only_owned_sources_and_keeps_failed_release() {
    let owner = start(13);
    let other = runtime(&[12, 13, 14]).unwrap();
    let bridge = other.physical.as_ref().unwrap();
    assert!(bridge.start().is_err());
    assert!(LINES[13].enabled.load(Ordering::Acquire));
    assert_eq!(LINES[12].masks.load(Ordering::Relaxed), 0);
    owner.runtime.physical.as_ref().unwrap().stop().unwrap();
    LINES[13].fail_enable.store(true, Ordering::Release);
    LINES[12].fail_release.store(true, Ordering::Release);
    assert!(matches!(
        bridge.start(),
        Err(AxVmError::LifecycleRollback { .. })
    ));
    assert!(bridge.start().is_err());
    assert!(!LINES[12].enabled.load(Ordering::Acquire));
    assert!(!LINES[13].enabled.load(Ordering::Acquire));
    // Even the suffix after the failing write belongs to the attempted batch.
    assert_eq!(LINES[13].enables.load(Ordering::Relaxed), 2);
    assert_eq!(LINES[14].enables.load(Ordering::Relaxed), 0);
    assert_eq!(LINES[14].masks.load(Ordering::Relaxed), 1);
    LINES[12].fail_release.store(false, Ordering::Release);
    LINES[13].fail_enable.store(false, Ordering::Release);
    bridge.stop().unwrap();
    bridge.start().unwrap();
    bridge.stop().unwrap();
}

#[test]
fn a_busy_delivery_returns_the_new_owner_unchanged_even_during_retry() {
    let first = HostClaimSlot::new();
    let next = HostClaimSlot::new();
    let irq = resolve_guest_external_irq(1, 18).unwrap();
    let mut initial = first.acquire(irq, CpuId(0)).unwrap();
    let mut successor = next.acquire(irq, CpuId(0)).unwrap();
    let mut state = delivery::Delivery::Idle;
    state.publish(first.issue_claim(irq, 81).unwrap()).unwrap();
    let reject = |state: &mut delivery::Delivery| {
        let refused = state
            .publish(next.issue_claim(irq, 82).unwrap())
            .unwrap_err();
        assert_eq!(next.recover_claim(refused).unwrap(), 82);
    };
    reject(&mut state);
    let injecting = state.begin_injection().unwrap();
    reject(&mut state);
    assert!(state.finish_injection(injecting, true).is_none());
    reject(&mut state);
    let completing = state.eoi().unwrap();
    reject(&mut state);
    let (retry, _) = first
        .complete_claim(completing, Err)
        .unwrap_err()
        .into_parts();
    state.finish_completion(Some(retry));
    reject(&mut state);
    let owner = state.take_for_completion().unwrap();
    assert_eq!(first.recover_claim(owner).unwrap(), 81);
    state.finish_completion(None);
    next.release(&mut successor).unwrap();
    first.release(&mut initial).unwrap();
}

#[test]
fn route_rejects_other_issuers_and_waits_for_a_reader_before_draining() {
    let device = start(15);
    let bridge = device.runtime.physical.as_ref().unwrap();
    for domain in [3, 4] {
        let other = HostClaimSlot::new();
        let irq = IrqId::new(IrqDomainId(domain), HwIrq(15));
        let mut lease = other.acquire(irq, CpuId(0)).unwrap();
        let foreign = other.issue_claim(irq, 23).unwrap();
        let rejected = publish_physical_external_claim(foreign).unwrap_err();
        assert_eq!(other.recover_claim(rejected).unwrap(), 23);
        other.release(&mut lease).unwrap();
    }
    route(15)
        .publish(issue(15, 24, None), |_| {
            assert!(bridge.stop().is_err());
            assert!(LINES[15].completed.lock().unwrap().is_empty());
        })
        .unwrap();
    bridge.stop().unwrap();
    assert_eq!(*LINES[15].completed.lock().unwrap(), [24]);
}

#[test]
fn ambiguous_domains_are_rejected_before_installing_any_mapping() {
    for sources in [&[16, 30][..], &[31]] {
        let mappings = sources
            .iter()
            .map(|&source| PassthroughInterrupt {
                host_controller: 1,
                controller_trigger: None,
                source,
                trigger: InterruptTriggerMode::EdgeTriggered,
            })
            .collect::<Vec<_>>();
        let planned = super::super::model(
            None,
            7,
            1,
            (BASE, 0x60_0000),
            &mappings,
            0,
            GuestIrqUse::AssignedDevice,
        );
        assert!(matches!(planned, Err(AxVmError::Unsupported { .. })));
    }
    assert!(runtime(&[16, 16]).is_err());
    assert!(runtime(&[0]).is_err());
    let device = start(16);
    device.runtime.physical.as_ref().unwrap().stop().unwrap();
}

fn acquire(source: u32, usage: GuestIrqUse) -> Result<GuestIrqLease, IrqError> {
    let id = resolve_guest_external_irq(1, source)?;
    GuestIrqLease::acquire(IrqTranslation { id, trigger: None }, CpuId(0), usage)
}

#[test]
fn entry_drain_precedes_binding_and_a_busy_slot_returns_the_line() {
    initialize_platform();
    let line = &LINES[19];
    let acquire = || acquire(19, GuestIrqUse::InterruptOnly);
    line.fail_sync.store(true, Ordering::Release);
    assert!(matches!(acquire(), Err(IrqError::Timeout)));
    assert_eq!(line.binds.load(Ordering::Relaxed), 0);
    line.fail_sync.store(false, Ordering::Release);
    let id = resolve_guest_external_irq(1, 19).unwrap();
    let mut other = line.slot.acquire(id, CpuId(0)).unwrap();
    assert!(matches!(acquire(), Err(IrqError::Busy)));
    assert_eq!(line.binds.load(Ordering::Relaxed), 1);
    line.slot.release(&mut other).unwrap();
    acquire().unwrap().release().unwrap();
    assert_eq!(line.masks.load(Ordering::Relaxed), 0);
}

#[test]
fn invalid_groups_do_not_program_or_consume_reserved_lines() {
    initialize_platform();
    GuestIrqLease::activate(&mut []).unwrap();
    let mut group = [
        acquire(20, GuestIrqUse::InterruptOnly).unwrap(),
        acquire(21, GuestIrqUse::AssignedDevice).unwrap(),
        acquire(30, GuestIrqUse::AssignedDevice).unwrap(),
    ];
    assert_eq!(
        GuestIrqLease::activate(&mut group[..2]),
        Err(IrqError::Busy)
    );
    assert_eq!(
        GuestIrqLease::activate(&mut group[1..]),
        Err(IrqError::Busy)
    );
    for (lease, source) in group.iter_mut().zip([20, 21, 30]) {
        assert_eq!(LINES[source].enables.load(Ordering::Relaxed), 0);
        lease.release().unwrap();
    }
}

#[test]
fn group_shutdown_retries_only_unfinished_masks_and_entry_fences() {
    let runtime = runtime(&[22, 23, 24]).unwrap();
    let bridge = runtime.physical.as_ref().unwrap();
    bridge.start().unwrap();
    let counts = || {
        [22usize, 23, 24].map(|i| {
            let line = &LINES[i];
            (
                line.masks.load(Ordering::Relaxed),
                line.syncs.load(Ordering::Relaxed),
            )
        })
    };
    LINES[23].fail_mask.store(true, Ordering::Release);
    assert!(bridge.stop().is_err());
    assert_eq!(counts(), [(1, 1), (1, 1), (1, 1)]);
    assert!(!LINES[22].enabled.load(Ordering::Acquire));
    assert!(LINES[23].enabled.load(Ordering::Acquire));
    assert!(!LINES[24].enabled.load(Ordering::Acquire));
    LINES[23].fail_mask.store(false, Ordering::Release);
    LINES[23].fail_sync.store(true, Ordering::Release);
    assert!(bridge.stop().is_err());
    assert!(bridge.start().is_err());
    assert_eq!(counts(), [(1, 1), (2, 2), (1, 2)]);
    LINES[23].fail_sync.store(false, Ordering::Release);
    bridge.stop().unwrap();
    assert_eq!(counts(), [(1, 2), (2, 3), (1, 2)]);
}

#[test]
fn late_eoi_and_failed_unbind_retain_the_lease_until_explicit_release() {
    initialize_platform();
    let acquire = || acquire(25, GuestIrqUse::InterruptOnly).unwrap();
    let mut lease = acquire();
    let original = lease.binding().unwrap();
    GuestIrqLease::activate(core::slice::from_mut(&mut lease)).unwrap();
    let token = issue(25, 7, None);
    assert_eq!(lease.synchronize(), Err(IrqError::Busy));
    assert_eq!(lease.release(), Err(IrqError::Busy));
    lease.mask().unwrap();
    assert_eq!(lease.release(), Err(IrqError::Busy));
    lease.synchronize().unwrap();
    assert_eq!(lease.release(), Err(IrqError::Busy));
    assert_eq!(lease.binding(), Some(original));
    ax_irq::riscv64_hv::complete_guest_external_claim(token, &mut || {}).unwrap();
    let line = &LINES[25];
    line.fail_release.store(true, Ordering::Release);
    assert_eq!(lease.release(), Err(IrqError::Controller));
    assert_eq!(lease.binding(), Some(original));
    line.fail_release.store(false, Ordering::Release);
    lease.release().unwrap();
    assert!(lease.binding().is_none());
    let mut next = acquire();
    assert_ne!(next.binding(), Some(original));
    GuestIrqLease::activate(core::slice::from_mut(&mut next)).unwrap();
    lease.mask().unwrap();
    lease.synchronize().unwrap();
    lease.release().unwrap();
    assert_eq!(
        GuestIrqLease::activate(core::slice::from_mut(&mut lease)),
        Err(IrqError::Busy)
    );
    assert!(line.enabled.load(Ordering::Acquire));
    assert_eq!(line.masks.load(Ordering::Relaxed), 1);
    next.mask().unwrap();
    next.synchronize().unwrap();
    next.release().unwrap();
}
