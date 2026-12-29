use std::{
    sync::{
        Arc, Barrier, Condvar, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use axdevice_base::{
    BusKind, Device, DeviceAccess, DeviceContext, DeviceError, DeviceVcpuId, Resource,
};

use super::*;
use crate::{
    PciBarDecodePolicy, PciBarIndex, PciBarRevision, PciMemoryBar,
    pci::root::{PciConfigWriteChange, PciConfigWriteOutcome, PciConfigWriteTransaction},
};

const DELAYED_BAR_OFFSET: u16 = 0x10;

/// A delayed-commit endpoint whose callbacks only record what they received.
fn delayed_bar_watch_function() -> Arc<BarWatchFunction> {
    Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: true,
    })
}

/// Prepares one delayed BAR relocation the way the current consumer does:
/// under this function's config writer lock, then with the lock released.
fn prepare_delayed_bar_write(
    binding: &PciRootBinding,
    root: &PciRootState,
    bdf: PciBdf,
    candidate: u64,
) -> PciConfigWriteTransaction {
    let writer = root.config_write_lock(bdf).unwrap().lock();
    let prepared = binding
        .prepare_config_write(
            bdf,
            ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap(),
            AccessWidth::Dword,
            candidate,
        )
        .unwrap();
    drop(writer);
    match prepared {
        PciConfigWriteOutcome::Delayed(intent) => intent,
        _ => panic!("a delayed-commit endpoint must produce an owned intent"),
    }
}

struct ReverseCommandFunction {
    first_entered: Arc<Barrier>,
    first_release: Arc<Barrier>,
    second_finished: Arc<Barrier>,
    first_started: AtomicBool,
    callbacks: RawSpinLock<Vec<PciCommandState>>,
    completions: RawSpinLock<Vec<PciCommandState>>,
    applied: RawSpinLock<Option<PciCommandState>>,
}

impl Device for ReverseCommandFunction {
    fn name(&self) -> &str {
        "reverse-command-test-function"
    }

    fn resources(&self) -> &[Resource] {
        &[]
    }

    fn read(&self, _access: &DeviceAccess, _context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        Err(DeviceError::NotFound)
    }

    fn write(
        &self,
        _access: &DeviceAccess,
        _value: u64,
        _context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        Ok(())
    }
}

impl PciFunction for ReverseCommandFunction {
    fn read_bar(
        &self,
        _access: PciBarAccess,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult<u64> {
        Ok(0)
    }

    fn write_bar(
        &self,
        _access: PciBarAccess,
        _value: u64,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        Ok(())
    }

    fn command_changed(
        &self,
        command: PciCommandState,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.callbacks.lock_irqsave().push(command);
        let mut applied = self.applied.lock_irqsave();
        if applied.is_none_or(|previous| command.revision() > previous.revision()) {
            *applied = Some(command);
        }
        drop(applied);
        if command.interrupt_disable() {
            self.first_started.store(true, Ordering::Release);
            self.first_entered.wait();
            self.first_release.wait();
        } else if self.first_started.load(Ordering::Acquire) {
            self.second_finished.wait();
        }
        self.completions.lock_irqsave().push(command);
        Ok(())
    }
}

#[test]
fn command_callbacks_can_complete_in_reverse_order_without_stale_state() {
    let function_id = DeviceNodeId::new("reverse-command-endpoint").unwrap();
    let mut builder = PciTopologyBuilder::new();
    builder
        .add_function(PciFunctionSpec::new(
            function_id.clone(),
            PciEndpointIdentity::new(0x1af4, 0x1042, PciClass::new(0x01, 0x80, 0)),
        ))
        .unwrap();
    let topology = Arc::new(builder.resolve(0xc000_0000..0xc100_0000).unwrap());
    let bdf = topology.function(&function_id).unwrap().bdf();
    let root = Arc::new(PciRootState::new(topology));
    let binding = Arc::new(PciRootBinding::new(
        DeviceNodeId::new("reverse-command-host").unwrap(),
        root,
    ));
    let function = Arc::new(ReverseCommandFunction {
        first_entered: Arc::new(Barrier::new(2)),
        first_release: Arc::new(Barrier::new(2)),
        second_finished: Arc::new(Barrier::new(2)),
        first_started: AtomicBool::new(false),
        callbacks: RawSpinLock::new_initialized(Vec::new()),
        completions: RawSpinLock::new_initialized(Vec::new()),
        applied: RawSpinLock::new_initialized(None),
    });
    let mut grants = Vec::new();
    let lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(31),
            function.clone(),
            &mut grants,
        )
        .unwrap();
    function.callbacks.lock_irqsave().clear();
    function.completions.lock_irqsave().clear();

    let first_binding = Arc::clone(&binding);
    let first = thread::spawn(move || {
        first_binding
            .write_config(
                bdf,
                ConfigOffset::new(4).unwrap(),
                AccessWidth::Word,
                0x0400,
            )
            .unwrap();
    });
    function.first_entered.wait();

    let second_binding = Arc::clone(&binding);
    let second = thread::spawn(move || {
        second_binding
            .write_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word, 0)
            .unwrap();
    });
    function.second_finished.wait();
    second.join().unwrap();
    function.first_release.wait();
    first.join().unwrap();

    let callbacks = function.callbacks.lock_irqsave();
    assert_eq!(callbacks.len(), 2);
    assert!(callbacks[0].interrupt_disable());
    assert!(!callbacks[1].interrupt_disable());
    assert!(callbacks[0].revision() < callbacks[1].revision());
    let completions = function.completions.lock_irqsave();
    assert_eq!(completions.len(), 2);
    assert!(!completions[0].interrupt_disable());
    assert!(completions[1].interrupt_disable());
    assert!(
        !function
            .applied
            .lock_irqsave()
            .as_ref()
            .unwrap()
            .interrupt_disable()
    );
    drop(lease);
}

#[test]
fn binding_dispatches_config_effects_and_command_transitions() {
    let effect = PciCapabilityEffectRegion::new(
        PciConfigEffectId::new(7),
        8,
        6,
        PciCapabilityEffectAccess::ReadWrite,
    )
    .unwrap();
    let capability = PciCapabilitySpec::new(
        PciCapabilityId::new(9),
        alloc::vec![0, 0, 0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0, 0, 0, 0, 0,],
        alloc::vec![0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0],
    )
    .unwrap()
    .with_effect(effect)
    .unwrap();
    let function_id = DeviceNodeId::new("effect-endpoint").unwrap();
    let mut builder = PciTopologyBuilder::new();
    builder
        .add_function(
            PciFunctionSpec::new(
                function_id.clone(),
                PciEndpointIdentity::new(0x1af4, 0x1041, PciClass::new(0xff, 0, 0)),
            )
            .with_capability(capability),
        )
        .unwrap();
    let topology = Arc::new(builder.resolve(0xc000_0000..0xc100_0000).unwrap());
    let bdf = topology.function(&function_id).unwrap().bdf();
    let root = Arc::new(PciRootState::new(Arc::clone(&topology)));
    let binding = Arc::new(PciRootBinding::new(
        DeviceNodeId::new("host").unwrap(),
        Arc::clone(&root),
    ));
    let recording = Arc::new(RecordingFunction {
        root,
        bdf,
        reads: RawSpinLock::new_initialized(Vec::new()),
        writes: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        reset_failures: RawSpinLock::new_initialized(0),
        withdrawals: RawSpinLock::new_initialized(0),
        withdraw_failures: RawSpinLock::new_initialized(0),
        irq_line: None,
        supports_effects: true,
        pending: false,
    });
    let mut grants = Vec::new();
    let lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(7),
            recording.clone(),
            &mut grants,
        )
        .unwrap();
    let capability_offset = topology
        .function(&function_id)
        .unwrap()
        .capabilities()
        .next()
        .unwrap()
        .offset()
        .value();

    // Selector bytes are ordinary root-owned storage. The effect must
    // observe their value captured by the same transaction.
    binding
        .write_config(
            bdf,
            ConfigOffset::new(capability_offset + 4).unwrap(),
            AccessWidth::Dword,
            0x6655_4433,
        )
        .unwrap();
    assert!(recording.reads.lock_irqsave().is_empty());
    assert!(recording.writes.lock_irqsave().is_empty());

    // A conventional dword read may straddle a live effect and the frozen
    // bytes beside it; the result must still include the endpoint value.
    assert_eq!(
        binding
            .read_config(
                bdf,
                ConfigOffset::new(capability_offset + 12).unwrap(),
                AccessWidth::Dword,
            )
            .unwrap(),
        0x5a
    );
    let partial = recording.reads.lock_irqsave().pop().unwrap();
    assert_eq!(partial.0.offset(), 12);
    assert_eq!(partial.0.width(), AccessWidth::Word);

    assert_eq!(
        binding
            .read_config(
                bdf,
                ConfigOffset::new(capability_offset + 8).unwrap(),
                AccessWidth::Dword,
            )
            .unwrap(),
        0x5a
    );
    let read = recording.reads.lock_irqsave().pop().unwrap();
    assert_eq!(read.0.capability(), PciCapabilityId::new(9));
    assert_eq!(read.0.effect(), PciConfigEffectId::new(7));
    assert_eq!(read.0.offset(), 8);
    assert_eq!(read.0.width(), AccessWidth::Dword);
    assert_eq!(read.1, DeviceId::new(7));
    assert_eq!(read.2, 0x1041_1af4);
    assert_eq!(
        &read.0.capability_snapshot().bytes()[..8],
        &[0, 0, 0x33, 0x44, 0x55, 0x66, 0, 0]
    );

    binding
        .write_config(
            bdf,
            ConfigOffset::new(capability_offset + 8).unwrap(),
            AccessWidth::Dword,
            0xfeed_beef,
        )
        .unwrap();
    let write = recording.writes.lock_irqsave().pop().unwrap();
    assert_eq!(write.0.value(), 0xfeed_beef);
    assert_eq!(write.1, DeviceId::new(7));
    assert_eq!(
        &write.0.capability_snapshot().bytes()[..8],
        &[0, 0, 0x33, 0x44, 0x55, 0x66, 0, 0]
    );

    // Effect results are not copied into root config storage: the next
    // read reaches the endpoint again and returns its fresh result.
    assert_eq!(
        binding
            .read_config(
                bdf,
                ConfigOffset::new(capability_offset + 8).unwrap(),
                AccessWidth::Dword,
            )
            .unwrap(),
        0x5a
    );
    let second_read = recording.reads.lock_irqsave().pop().unwrap();
    assert_eq!(second_read.0.effect(), PciConfigEffectId::new(7));
    assert_eq!(second_read.1, DeviceId::new(7));

    binding
        .write_config(
            bdf,
            ConfigOffset::new(4).unwrap(),
            AccessWidth::Word,
            0x0406,
        )
        .unwrap();
    let command = recording.commands.lock_irqsave().pop().unwrap();
    assert!(command.0.memory_space_enable());
    assert!(command.0.bus_master_enable());
    assert!(command.0.interrupt_disable());
    assert_eq!(command.1, DeviceId::new(7));

    assert!(matches!(
        binding.write_config(
            bdf,
            ConfigOffset::new(capability_offset + 12).unwrap(),
            AccessWidth::Dword,
            0xfeed_beef,
        ),
        Err(DeviceError::InvalidInput { .. })
    ));
    assert!(recording.writes.lock_irqsave().is_empty());

    drop(lease);
    assert!(matches!(
        binding.read_config(
            bdf,
            ConfigOffset::new(capability_offset + 8).unwrap(),
            AccessWidth::Dword,
        ),
        Err(DeviceError::InvalidInput { .. })
    ));
}

#[test]
fn capability_header_dword_write_reaches_the_first_word_effect() {
    let effect = PciCapabilityEffectRegion::new(
        PciConfigEffectId::new(7),
        2,
        2,
        PciCapabilityEffectAccess::ReadWrite,
    )
    .unwrap();
    let capability = PciCapabilitySpec::new(
        PciCapabilityId::new(9),
        alloc::vec![0x11, 0x22, 0x33, 0x44],
        alloc::vec![0; 4],
    )
    .unwrap()
    .with_effect(effect)
    .unwrap();
    let function_id = DeviceNodeId::new("capability-header-effect-endpoint").unwrap();
    let mut builder = PciTopologyBuilder::new();
    builder
        .add_function(
            PciFunctionSpec::new(
                function_id.clone(),
                PciEndpointIdentity::new(0x1af4, 0x1041, PciClass::new(0xff, 0, 0)),
            )
            .with_capability(capability),
        )
        .unwrap();
    let topology = Arc::new(builder.resolve(0xc000_0000..0xc100_0000).unwrap());
    let bdf = topology.function(&function_id).unwrap().bdf();
    let root = Arc::new(PciRootState::new(Arc::clone(&topology)));
    let binding = Arc::new(PciRootBinding::new(
        DeviceNodeId::new("capability-header-effect-host").unwrap(),
        Arc::clone(&root),
    ));
    let recording = Arc::new(RecordingFunction {
        root,
        bdf,
        reads: RawSpinLock::new_initialized(Vec::new()),
        writes: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        reset_failures: RawSpinLock::new_initialized(0),
        withdrawals: RawSpinLock::new_initialized(0),
        withdraw_failures: RawSpinLock::new_initialized(0),
        irq_line: None,
        supports_effects: true,
        pending: false,
    });
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(7),
            recording.clone(),
            &mut grants,
        )
        .unwrap();
    let capability_offset = topology
        .function(&function_id)
        .unwrap()
        .capabilities()
        .next()
        .unwrap()
        .offset();

    binding
        .write_config(bdf, capability_offset, AccessWidth::Dword, 0xc000_dead)
        .unwrap();
    assert_eq!(
        binding
            .read_config(bdf, capability_offset, AccessWidth::Dword)
            .unwrap(),
        0x005a_0009
    );

    let write = recording.writes.lock_irqsave().pop().unwrap();
    assert_eq!(write.0.capability(), PciCapabilityId::new(9));
    assert_eq!(write.0.effect(), PciConfigEffectId::new(7));
    assert_eq!(write.0.offset(), 2);
    assert_eq!(write.0.width(), AccessWidth::Word);
    assert_eq!(write.0.value(), 0xc000);
    assert_eq!(
        write.0.capability_snapshot().bytes(),
        &[0x11, 0x22, 0x33, 0x44]
    );
}

#[test]
fn dynamic_interrupt_status_is_read_from_the_bound_endpoint() {
    let function_id = DeviceNodeId::new("intx-endpoint").unwrap();
    let mut builder = PciTopologyBuilder::new();
    builder
        .add_function(
            PciFunctionSpec::new(
                function_id.clone(),
                PciEndpointIdentity::new(0x1af4, 0x1041, PciClass::new(0xff, 0, 0)),
            )
            .with_intx(crate::PciIntxRequirement::new(
                crate::PciIntxPin::A,
                crate::ResourceSlot::new("intx").unwrap(),
            ))
            .unwrap(),
        )
        .unwrap();
    let route = crate::PciIntxRouter::new(
        InterruptControllerId::new(0),
        [
            ControllerInputId::new(16),
            ControllerInputId::new(17),
            ControllerInputId::new(18),
            ControllerInputId::new(19),
        ],
        [16, 17, 18, 19],
        InterruptTrigger::LevelTriggered,
        InterruptSharing::Shared,
    )
    .resolve(&function_id, PciBdf::bus_zero(0), crate::PciIntxPin::A)
    .unwrap();
    builder.set_intx_route(&function_id, route).unwrap();
    let topology = Arc::new(builder.resolve(0xc000_0000..0xc100_0000).unwrap());
    let bdf = topology.function(&function_id).unwrap().bdf();
    assert!(topology.function(&function_id).unwrap().intx().is_some());
    let root = Arc::new(PciRootState::new(Arc::clone(&topology)));
    let binding = Arc::new(PciRootBinding::new(
        DeviceNodeId::new("host").unwrap(),
        root,
    ));
    let recording = Arc::new(RecordingFunction {
        root: Arc::clone(&binding.root),
        bdf,
        reads: RawSpinLock::new_initialized(Vec::new()),
        writes: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        reset_failures: RawSpinLock::new_initialized(0),
        withdrawals: RawSpinLock::new_initialized(0),
        withdraw_failures: RawSpinLock::new_initialized(0),
        irq_line: None,
        supports_effects: false,
        pending: true,
    });
    let mut grants = Vec::new();
    let lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(9),
            recording.clone(),
            &mut grants,
        )
        .unwrap();

    assert_eq!(
        binding
            .read_config(bdf, ConfigOffset::new(0x06).unwrap(), AccessWidth::Byte)
            .unwrap()
            & 0x08,
        0x08
    );
    drop(lease);
    // Teardown invokes endpoint-owned final IRQ withdrawal after the
    // binding admission has been closed and drained.
    assert_eq!(*recording.withdrawals.lock_irqsave(), 1);
    assert_eq!(
        binding
            .read_config(bdf, ConfigOffset::new(0x06).unwrap(), AccessWidth::Byte)
            .unwrap()
            & 0x08,
        0
    );
}

struct BarWatchFunction {
    assignments: RawSpinLock<Vec<BarAssignment>>,
    relocations: RawSpinLock<Vec<(PciBarIndex, u64)>>,
    commands: RawSpinLock<Vec<PciCommandState>>,
    resets: RawSpinLock<Vec<PciCommandState>>,
    fail_assignment: bool,
    fail_callbacks: AtomicBool,
    gate_callbacks: AtomicBool,
    callback_gate: Option<CallbackGate>,
    reset_gate: Option<CallbackGate>,
    delayed_config_commit: bool,
}

struct CallbackGate {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}

struct TestRoutedContext {
    device: DeviceId,
}

/// Counts routed-context entries so a delayed transition cannot silently fall
/// back to the legacy endpoint path.
struct RecordingRoutedContext {
    device: DeviceId,
    routed_entries: usize,
}

impl RecordingRoutedContext {
    fn new(device: DeviceId) -> Self {
        Self {
            device,
            routed_entries: 0,
        }
    }
}

impl DeviceContext for RecordingRoutedContext {
    fn device_id(&self) -> DeviceId {
        self.device
    }

    fn with_routed_device(
        &mut self,
        grant: &axdevice_base::RoutedDeviceGrant,
        callback: &mut dyn FnMut(&mut dyn DeviceContext) -> DeviceResult,
    ) -> DeviceResult {
        if !grant.admission_is_open() {
            return Err(DeviceError::InvalidState {
                operation: "enter routed PCI endpoint context",
                detail: "the test route grant is closed".into(),
            });
        }
        self.routed_entries += 1;
        callback(self)
    }
}

struct TestReleaseGate {
    released: StdMutex<bool>,
    wake: Condvar,
}

impl TestReleaseGate {
    fn new() -> Self {
        Self {
            released: StdMutex::new(false),
            wake: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut released = self
            .released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*released {
            released = self
                .wake
                .wait(released)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn release(&self) {
        let mut released = self
            .released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *released = true;
        self.wake.notify_all();
    }
}

const ECAM_BASE: u64 = 0x2000_0000;
const ECAM_SIZE: u64 = 0x0100_0000;

impl TestRoutedContext {
    fn new(device: DeviceId) -> Self {
        Self { device }
    }
}

fn ecam_access(bdf: PciBdf, offset: ConfigOffset, width: AccessWidth) -> DeviceAccess {
    let address = ECAM_BASE
        + (u64::from(bdf.bus()) << 20)
        + (u64::from(bdf.device()) << 15)
        + (u64::from(bdf.function()) << 12)
        + u64::from(offset.value());
    DeviceAccess::new(DeviceVcpuId::new(0), BusKind::Mmio, address, width)
}

fn config_frontend(binding: &Arc<PciRootBinding>) -> Arc<crate::PciEcamConfigFrontend> {
    Arc::new(
        crate::PciEcamConfigFrontend::try_new(ECAM_BASE, ECAM_SIZE, Arc::clone(binding)).unwrap(),
    )
}

impl DeviceContext for TestRoutedContext {
    fn device_id(&self) -> DeviceId {
        self.device
    }

    fn with_routed_device(
        &mut self,
        grant: &axdevice_base::RoutedDeviceGrant,
        callback: &mut dyn FnMut(&mut dyn DeviceContext) -> DeviceResult,
    ) -> DeviceResult {
        if !grant.admission_is_open() {
            return Err(DeviceError::InvalidState {
                operation: "enter routed PCI endpoint context",
                detail: "the test route grant is closed".into(),
            });
        }
        callback(self)
    }
}

impl BarWatchFunction {
    fn wait_at_callback_gate(&self) {
        if !self.gate_callbacks.load(Ordering::Acquire) {
            return;
        }
        if let Some(gate) = &self.callback_gate {
            gate.entered.wait();
            gate.release.wait();
        }
    }
}

impl Device for BarWatchFunction {
    fn name(&self) -> &str {
        "bar-watch-function"
    }

    fn resources(&self) -> &[Resource] {
        &[]
    }

    fn read(&self, _access: &DeviceAccess, _context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        Err(DeviceError::NotFound)
    }

    fn write(
        &self,
        _access: &DeviceAccess,
        _value: u64,
        _context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        Err(DeviceError::NotFound)
    }
}

impl PciFunction for BarWatchFunction {
    fn requires_delayed_config_commit(&self) -> bool {
        self.delayed_config_commit
    }

    fn read_bar(
        &self,
        _access: PciBarAccess,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult<u64> {
        Ok(0)
    }

    fn write_bar(
        &self,
        _access: PciBarAccess,
        _value: u64,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        Ok(())
    }

    fn command_changed(
        &self,
        command: PciCommandState,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.wait_at_callback_gate();
        if self.fail_callbacks.load(Ordering::Acquire) {
            return Err(DeviceError::InvalidState {
                operation: "apply PCI command transition",
                detail: "injected test failure".into(),
            });
        }
        self.commands.lock_irqsave().push(command);
        Ok(())
    }

    fn notify_bar_assignment(&self, bars: &[BarAssignment]) -> DeviceResult {
        if self.fail_assignment {
            return Err(DeviceError::InvalidState {
                operation: "accept assigned BAR table",
                detail: "injected test failure".into(),
            });
        }
        *self.assignments.lock_irqsave() = bars.to_vec();
        Ok(())
    }

    fn notify_bar_relocated(
        &self,
        bar: PciBarIndex,
        new_gpa: u64,
        _revision: PciBarRevision,
    ) -> DeviceResult {
        self.wait_at_callback_gate();
        if self.fail_callbacks.load(Ordering::Acquire) {
            return Err(DeviceError::InvalidState {
                operation: "apply PCI BAR relocation",
                detail: "injected test failure".into(),
            });
        }
        self.relocations.lock_irqsave().push((bar, new_gpa));
        Ok(())
    }

    fn reset(&self, command: PciCommandState) -> DeviceResult {
        self.resets.lock_irqsave().push(command);
        if let Some(gate) = &self.reset_gate {
            gate.entered.wait();
            gate.release.wait();
        }
        Ok(())
    }

    fn direct_mappings(&self) -> Vec<crate::DirectMapping> {
        self.assignments
            .lock_irqsave()
            .iter()
            .map(|bar| {
                crate::DirectMapping::new(bar.gpa(), 0x2000_0000, bar.size(), false, "test")
                    .unwrap()
            })
            .collect()
    }
}

fn bar_watch_binding(
    function_id: &DeviceNodeId,
) -> (Arc<PciRootBinding>, Arc<PciRootState>, PciBdf, u64) {
    let mut builder = PciTopologyBuilder::new();
    builder
        .add_function(
            PciFunctionSpec::new(
                function_id.clone(),
                PciEndpointIdentity::new(0x1af4, 0x1110, PciClass::new(0x05, 0x00, 0)),
            )
            .with_bar(
                PciMemoryBar::new(PciBarIndex::new(0).unwrap(), 0x1_0000)
                    .unwrap()
                    .with_decode_policy(PciBarDecodePolicy::RelocatableWithinHostAperture),
            )
            .unwrap(),
        )
        .unwrap();
    let topology = Arc::new(builder.resolve(0xc000_0000..0xc100_0000).unwrap());
    let bdf = topology.function(function_id).unwrap().bdf();
    let bar_gpa = topology
        .function(function_id)
        .unwrap()
        .bar(PciBarIndex::new(0).unwrap())
        .unwrap()
        .address();
    let root = Arc::new(PciRootState::new(topology));
    let binding = Arc::new(PciRootBinding::new(
        DeviceNodeId::new("bar-watch-host").unwrap(),
        Arc::clone(&root),
    ));
    (binding, root, bdf, bar_gpa)
}

fn two_bar_watch_bindings() -> (
    Arc<PciRootBinding>,
    Arc<PciRootState>,
    PciBdf,
    PciBdf,
    u64,
    u64,
) {
    let alpha = DeviceNodeId::new("bar-watch-alpha").unwrap();
    let beta = DeviceNodeId::new("bar-watch-beta").unwrap();
    let bar = PciMemoryBar::new(PciBarIndex::new(0).unwrap(), 0x1_0000)
        .unwrap()
        .with_decode_policy(PciBarDecodePolicy::RelocatableWithinHostAperture);
    let mut builder = PciTopologyBuilder::new();
    for function_id in [&alpha, &beta] {
        builder
            .add_function(
                PciFunctionSpec::new(
                    function_id.clone(),
                    PciEndpointIdentity::new(0x1af4, 0x1110, PciClass::new(0x05, 0x00, 0)),
                )
                .with_bar(bar.clone())
                .unwrap(),
            )
            .unwrap();
    }
    let topology = Arc::new(builder.resolve(0xc000_0000..0xc100_0000).unwrap());
    let alpha_bdf = topology.function(&alpha).unwrap().bdf();
    let beta_bdf = topology.function(&beta).unwrap().bdf();
    let alpha_gpa = topology
        .function(&alpha)
        .unwrap()
        .bar(bar.index())
        .unwrap()
        .address();
    let beta_gpa = topology
        .function(&beta)
        .unwrap()
        .bar(bar.index())
        .unwrap()
        .address();
    let root = Arc::new(PciRootState::new(topology));
    let binding = Arc::new(PciRootBinding::new(
        DeviceNodeId::new("bar-watch-dual-host").unwrap(),
        Arc::clone(&root),
    ));
    (binding, root, alpha_bdf, beta_bdf, alpha_gpa, beta_gpa)
}

#[test]
fn bound_endpoint_observes_assignment_and_relocation_of_its_bars() {
    let function_id = DeviceNodeId::new("bar-watch-endpoint").unwrap();
    let (binding, _root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: false,
    });
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(3),
            function.clone(),
            &mut grants,
        )
        .unwrap();

    // The bind-time notification carries the resolved BAR table.
    assert_eq!(
        *function.assignments.lock_irqsave(),
        vec![BarAssignment::new(
            PciBarIndex::new(0).unwrap(),
            bar_gpa,
            0x1_0000
        )]
    );
    assert_eq!(function.direct_mappings().len(), 1);

    // An accepted relocation through a routed config write notifies the
    // endpoint; a rejected relocation does not.
    let relocated = 0xc008_0000;
    binding
        .write_config(
            bdf,
            ConfigOffset::new(0x10).unwrap(),
            AccessWidth::Dword,
            relocated,
        )
        .unwrap();
    assert_eq!(
        *function.relocations.lock_irqsave(),
        vec![(PciBarIndex::new(0).unwrap(), relocated)]
    );

    // A candidate outside the host aperture is rejected and never notified.
    binding
        .write_config(
            bdf,
            ConfigOffset::new(0x10).unwrap(),
            AccessWidth::Dword,
            0x8000_0000,
        )
        .unwrap();
    assert_eq!(function.relocations.lock_irqsave().len(), 1);
}

#[test]
fn failing_bar_assignment_notification_rolls_the_bind_back() {
    let function_id = DeviceNodeId::new("bar-watch-failing-endpoint").unwrap();
    let (binding, _root, _bdf, _gpa) = bar_watch_binding(&function_id);
    let failing = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: true,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: false,
    });
    let mut grants = Vec::new();
    assert!(
        binding
            .bind_registered(&function_id, DeviceId::new(4), failing, &mut grants)
            .is_err()
    );
    assert!(grants.is_empty());

    // The rolled-back bind must not pin the route: a healthy endpoint can
    // bind the same function afterwards.
    let healthy = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: false,
    });
    binding
        .bind_registered(&function_id, DeviceId::new(5), healthy.clone(), &mut grants)
        .unwrap();
    assert_eq!(healthy.assignments.lock_irqsave().len(), 1);
}

#[test]
fn waiting_opt_in_write_serializes_after_same_bdf_commit() {
    let function_id = DeviceNodeId::new("delayed-command-watch-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let callback_gate = CallbackGate {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
    };
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: Some(CallbackGate {
            entered: Arc::clone(&callback_gate.entered),
            release: Arc::clone(&callback_gate.release),
        }),
        reset_gate: None,
        delayed_config_commit: true,
    });
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(33),
            function.clone(),
            &mut grants,
        )
        .unwrap();
    function.gate_callbacks.store(true, Ordering::Release);

    let command_offset = ConfigOffset::new(4).unwrap();
    let frontend = config_frontend(&binding);
    let command_frontend = Arc::clone(&frontend);
    let pending = thread::spawn(move || {
        let mut context = TestRoutedContext::new(DeviceId::new(33));
        command_frontend.write(
            &ecam_access(bdf, command_offset, AccessWidth::Word),
            0x2,
            &mut context,
        )
    });
    callback_gate.entered.wait();

    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0
    );
    assert!(root.resolve_bar(bar_gpa, AccessWidth::Byte).is_none());

    let (waited_sender, waited_receiver) = mpsc::channel();
    let second_frontend = Arc::clone(&frontend);
    let second = thread::spawn(move || {
        crate::host_lock_provider::NEXT_MUTEX_WAIT.with(|slot| {
            *slot.borrow_mut() = Some(waited_sender);
        });
        let mut context = TestRoutedContext::new(DeviceId::new(33));
        second_frontend.write(
            &ecam_access(bdf, command_offset, AccessWidth::Word),
            0x6,
            &mut context,
        )
    });
    let observed_wait = waited_receiver.recv_timeout(Duration::from_secs(2)) == Ok(true);
    let committed_while_waiting = root
        .read_config(bdf, command_offset, AccessWidth::Word)
        .unwrap()
        == 0;

    function.gate_callbacks.store(false, Ordering::Release);
    callback_gate.release.wait();
    let first_result = pending.join().unwrap();
    let second_result = second.join().unwrap();
    assert!(
        observed_wait,
        "the second config write must wait for the first BDF writer"
    );
    assert!(
        committed_while_waiting,
        "the first transaction must remain unpublished while its callback is blocked"
    );
    first_result.unwrap();
    second_result.unwrap();
    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0x6
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );
}

#[test]
fn write_waits_on_stable_bdf_lock_across_opt_in_publication() {
    let function_id = DeviceNodeId::new("stable-writer-publication-endpoint").unwrap();
    let (binding, root, bdf, _) = bar_watch_binding(&function_id);
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: true,
    });
    let frontend = config_frontend(&binding);
    let writer_lock = root.config_write_lock(bdf).unwrap().lock();

    let (waited_sender, waited_receiver) = mpsc::channel();
    let write_frontend = Arc::clone(&frontend);
    let write = thread::spawn(move || {
        crate::host_lock_provider::NEXT_MUTEX_WAIT.with(|slot| {
            *slot.borrow_mut() = Some(waited_sender);
        });
        let mut context = TestRoutedContext::new(DeviceId::new(36));
        write_frontend.write(
            &ecam_access(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word),
            0x2,
            &mut context,
        )
    });
    let observed_wait = waited_receiver.recv_timeout(Duration::from_secs(2)) == Ok(true);

    let mut grants = Vec::new();
    let lease = binding
        .bind_registered(&function_id, DeviceId::new(36), function, &mut grants)
        .unwrap();
    drop(writer_lock);
    let write_result = write.join().unwrap();
    assert!(
        observed_wait,
        "an unbound write must wait on the stable BDF lock before preparation"
    );
    write_result.unwrap();
    assert_eq!(
        root.read_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word)
            .unwrap(),
        0x2
    );
    drop(lease);
}

#[test]
fn reset_window_rejects_concurrent_command_and_bar_writes() {
    let function_id = DeviceNodeId::new("reset-window-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let reset_gate = CallbackGate {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
    };
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: Some(CallbackGate {
            entered: Arc::clone(&reset_gate.entered),
            release: Arc::clone(&reset_gate.release),
        }),
        delayed_config_commit: true,
    });
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(37),
            function.clone(),
            &mut grants,
        )
        .unwrap();
    function.commands.lock_irqsave().clear();
    function.relocations.lock_irqsave().clear();

    let frontend = config_frontend(&binding);
    let reset_binding = Arc::clone(&binding);
    let reset = thread::spawn(move || reset_binding.reset());
    reset_gate.entered.wait();

    let command_result =
        binding.write_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word, 0x2);
    let relocated = 0xc008_0000;
    let mut bar_context = TestRoutedContext::new(DeviceId::new(37));
    let bar_result = frontend.write(
        &ecam_access(bdf, ConfigOffset::new(0x10).unwrap(), AccessWidth::Dword),
        relocated,
        &mut bar_context,
    );
    let command_during_reset =
        root.read_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word);
    let bar_during_reset =
        root.read_config(bdf, ConfigOffset::new(0x10).unwrap(), AccessWidth::Dword);
    let commands_during_reset = function.commands.lock_irqsave().clone();
    let relocations_during_reset = function.relocations.lock_irqsave().clone();
    let resets_during_reset = function.resets.lock_irqsave().clone();

    reset_gate.release.wait();
    let reset_result = reset.join().expect("reset thread must exit after its gate");

    let command_after_reset =
        root.read_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word);
    let bar_after_reset =
        root.read_config(bdf, ConfigOffset::new(0x10).unwrap(), AccessWidth::Dword);

    let post_command_result =
        binding.write_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word, 0x2);
    let mut post_bar_context = TestRoutedContext::new(DeviceId::new(37));
    let post_bar_result = frontend.write(
        &ecam_access(bdf, ConfigOffset::new(0x10).unwrap(), AccessWidth::Dword),
        relocated,
        &mut post_bar_context,
    );
    let command_after_writes =
        root.read_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word);
    let bar_after_writes =
        root.read_config(bdf, ConfigOffset::new(0x10).unwrap(), AccessWidth::Dword);
    let commands_after = function.commands.lock_irqsave().clone();
    let relocations_after = function.relocations.lock_irqsave().clone();
    let resets_after = function.resets.lock_irqsave().clone();
    let route_after = root
        .resolve_bar(relocated, AccessWidth::Byte)
        .map(|route| route.bdf());

    assert!(
        matches!(
            command_result.as_ref(),
            Err(DeviceError::ResourceBusy { .. })
        ),
        "legacy Command write during reset returned {command_result:?}"
    );
    assert!(
        matches!(bar_result.as_ref(), Err(DeviceError::ResourceBusy { .. })),
        "ECAM BAR write during reset returned {bar_result:?}"
    );
    assert_eq!(
        command_during_reset,
        Ok(0),
        "reset snapshot Command changed before reset release"
    );
    assert_eq!(
        bar_during_reset,
        Ok(bar_gpa),
        "reset snapshot BAR changed before reset release"
    );
    assert!(
        commands_during_reset.is_empty(),
        "reset-window Command write reached the endpoint callback"
    );
    assert!(
        relocations_during_reset.is_empty(),
        "reset-window BAR write reached the endpoint callback"
    );
    assert_eq!(
        resets_during_reset.len(),
        1,
        "endpoint reset callback count during reset gate"
    );
    assert!(!resets_during_reset[0].memory_space_enable());
    assert!(!resets_during_reset[0].bus_master_enable());
    assert!(
        reset_result.is_ok(),
        "public binding reset returned {reset_result:?}"
    );
    assert_eq!(
        command_after_reset,
        Ok(0),
        "post-reset Command did not restore power-on state"
    );
    assert_eq!(
        bar_after_reset,
        Ok(bar_gpa),
        "post-reset BAR did not restore its planned address"
    );
    assert!(
        post_command_result.is_ok(),
        "post-reset legacy Command write returned {post_command_result:?}"
    );
    assert!(
        post_bar_result.is_ok(),
        "post-reset ECAM BAR write returned {post_bar_result:?}"
    );
    assert_eq!(
        command_after_writes,
        Ok(0x2),
        "post-reset Command write was not committed"
    );
    assert_eq!(
        bar_after_writes,
        Ok(relocated),
        "post-reset BAR write was not committed"
    );
    assert_eq!(commands_after.len(), 1);
    assert!(commands_after[0].memory_space_enable());
    assert!(!commands_after[0].bus_master_enable());
    assert_eq!(
        relocations_after,
        vec![(PciBarIndex::new(0).unwrap(), relocated)]
    );
    assert_eq!(resets_after.len(), 1);
    assert_eq!(route_after, Some(bdf));
}

#[test]
fn reset_waits_for_successful_delayed_config_callback_to_commit() {
    let function_id = DeviceNodeId::new("reset-during-commit-endpoint").unwrap();
    let (binding, root, bdf, _) = bar_watch_binding(&function_id);
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: true,
    });
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(34),
            function.clone(),
            &mut grants,
        )
        .unwrap();

    let admission = binding
        .router
        .state
        .lock()
        .endpoints
        .get(&DeviceId::new(34))
        .unwrap()
        .token
        .admission
        .clone();
    let (drain_sender, drain_receiver) = mpsc::channel();
    let drain_release = Arc::new(TestReleaseGate::new());
    let hook_drain_release = Arc::clone(&drain_release);
    admission.set_drain_observed_hook(Arc::new(move || {
        let _ = drain_sender.send(());
        hook_drain_release.wait();
    }));

    let commit_entered = Arc::new(Barrier::new(2));
    let commit_release = Arc::new(Barrier::new(2));
    binding.set_config_commit_hook({
        let commit_entered = Arc::clone(&commit_entered);
        let commit_release = Arc::clone(&commit_release);
        Arc::new(move || {
            commit_entered.wait();
            commit_release.wait();
        })
    });

    let frontend = config_frontend(&binding);
    let write_frontend = Arc::clone(&frontend);
    let write = thread::spawn(move || {
        let mut context = TestRoutedContext::new(DeviceId::new(34));
        write_frontend.write(
            &ecam_access(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word),
            0x2,
            &mut context,
        )
    });
    commit_entered.wait();

    let reset_binding = Arc::clone(&binding);
    let reset = thread::spawn(move || reset_binding.reset_lifecycle());
    let observed_drain = drain_receiver.recv_timeout(Duration::from_secs(2)).is_ok();

    commit_release.wait();
    let write_result = write.join().unwrap();
    drain_release.release();
    let reset_result = reset.join().unwrap();
    assert!(
        observed_drain,
        "reset must wait while the successful callback still owns its route lease"
    );
    write_result.expect("the delayed config transition must commit before reset drains it");
    reset_result.unwrap();
    let resets = function.resets.lock_irqsave();
    assert_eq!(resets.len(), 1);
    assert!(!resets[0].memory_space_enable());
    assert!(!resets[0].bus_master_enable());
    drop(resets);
    assert_eq!(
        root.read_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word)
            .unwrap(),
        0
    );
}

#[test]
fn unbind_waits_for_successful_delayed_config_callback_to_commit() {
    let function_id = DeviceNodeId::new("unbind-during-commit-endpoint").unwrap();
    let (binding, root, bdf, _) = bar_watch_binding(&function_id);
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: true,
    });
    let mut grants = Vec::new();
    let lease = binding
        .bind_registered(&function_id, DeviceId::new(35), function, &mut grants)
        .unwrap();

    let commit_entered = Arc::new(Barrier::new(2));
    let commit_release = Arc::new(Barrier::new(2));
    binding.set_config_commit_hook({
        let commit_entered = Arc::clone(&commit_entered);
        let commit_release = Arc::clone(&commit_release);
        Arc::new(move || {
            commit_entered.wait();
            commit_release.wait();
        })
    });

    let frontend = config_frontend(&binding);
    let write_frontend = Arc::clone(&frontend);
    let write = thread::spawn(move || {
        let mut context = TestRoutedContext::new(DeviceId::new(35));
        write_frontend.write(
            &ecam_access(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word),
            0x2,
            &mut context,
        )
    });
    commit_entered.wait();

    let (waited_sender, waited_receiver) = mpsc::channel();
    let unbind = thread::spawn(move || {
        crate::host_lock_provider::NEXT_MUTEX_WAIT.with(|slot| {
            *slot.borrow_mut() = Some(waited_sender);
        });
        drop(lease);
    });
    let observed_wait = waited_receiver.recv_timeout(Duration::from_secs(2)) == Ok(true);

    commit_release.wait();
    let write_result = write.join().unwrap();
    unbind.join().unwrap();
    assert!(
        observed_wait,
        "unbind must wait while the successful callback still owns its delayed transaction"
    );
    write_result.expect("unbind must not expire a config transaction whose callback succeeded");
    assert_eq!(
        root.read_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word)
            .unwrap(),
        0x2
    );
    assert!(binding.router.state.lock().endpoints.is_empty());
}

#[test]
fn failed_endpoint_callbacks_keep_committed_state_and_same_value_retry_commits() {
    let function_id = DeviceNodeId::new("transactional-bar-watch-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let callback_gate = CallbackGate {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
    };
    let function = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: Some(CallbackGate {
            entered: Arc::clone(&callback_gate.entered),
            release: Arc::clone(&callback_gate.release),
        }),
        reset_gate: None,
        delayed_config_commit: true,
    });
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(6),
            function.clone(),
            &mut grants,
        )
        .unwrap();
    let command_offset = ConfigOffset::new(4).unwrap();

    function.fail_callbacks.store(true, Ordering::Release);
    function.gate_callbacks.store(true, Ordering::Release);
    let command_binding = Arc::clone(&binding);
    let command_write = thread::spawn(move || {
        command_binding.write_config(bdf, command_offset, AccessWidth::Word, 0x2)
    });
    callback_gate.entered.wait();
    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0
    );
    assert!(root.resolve_bar(bar_gpa, AccessWidth::Byte).is_none());
    callback_gate.release.wait();
    assert!(command_write.join().unwrap().is_err());

    function.fail_callbacks.store(false, Ordering::Release);
    function.gate_callbacks.store(false, Ordering::Release);
    binding
        .write_config(bdf, command_offset, AccessWidth::Word, 0x2)
        .unwrap();
    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0x2
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );

    let bar_offset = ConfigOffset::new(0x10).unwrap();
    binding
        .write_config(bdf, bar_offset, AccessWidth::Dword, u64::from(u32::MAX))
        .unwrap();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        0xffff_0000
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );

    let relocated = 0xc008_0000;
    function.fail_callbacks.store(true, Ordering::Release);
    function.gate_callbacks.store(true, Ordering::Release);
    let bar_binding = Arc::clone(&binding);
    let bar_write = thread::spawn(move || {
        bar_binding.write_config(bdf, bar_offset, AccessWidth::Dword, relocated)
    });
    callback_gate.entered.wait();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        0xffff_0000
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );
    assert!(root.resolve_bar(relocated, AccessWidth::Byte).is_none());
    callback_gate.release.wait();
    assert!(bar_write.join().unwrap().is_err());
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        bar_gpa
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );
    assert!(root.resolve_bar(relocated, AccessWidth::Byte).is_none());

    function.fail_callbacks.store(false, Ordering::Release);
    function.gate_callbacks.store(false, Ordering::Release);
    binding
        .write_config(bdf, bar_offset, AccessWidth::Dword, relocated)
        .unwrap();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        relocated
    );
    assert!(root.resolve_bar(bar_gpa, AccessWidth::Byte).is_none());
    assert_eq!(
        root.resolve_bar(relocated, AccessWidth::Byte)
            .unwrap()
            .bdf(),
        bdf
    );
    assert_eq!(
        *function.relocations.lock_irqsave(),
        vec![(PciBarIndex::new(0).unwrap(), relocated)]
    );
}

#[test]
fn pending_bar_relocation_protects_committed_and_reserved_windows() {
    let (binding, root, alpha_bdf, beta_bdf, alpha_gpa, beta_gpa) = two_bar_watch_bindings();
    let callback_gate = CallbackGate {
        entered: Arc::new(Barrier::new(2)),
        release: Arc::new(Barrier::new(2)),
    };
    let alpha = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: Some(CallbackGate {
            entered: Arc::clone(&callback_gate.entered),
            release: Arc::clone(&callback_gate.release),
        }),
        reset_gate: None,
        delayed_config_commit: true,
    });
    let beta = Arc::new(BarWatchFunction {
        assignments: RawSpinLock::new_initialized(Vec::new()),
        relocations: RawSpinLock::new_initialized(Vec::new()),
        commands: RawSpinLock::new_initialized(Vec::new()),
        resets: RawSpinLock::new_initialized(Vec::new()),
        fail_assignment: false,
        fail_callbacks: AtomicBool::new(false),
        gate_callbacks: AtomicBool::new(false),
        callback_gate: None,
        reset_gate: None,
        delayed_config_commit: true,
    });
    let mut grants = Vec::new();
    let _alpha_lease = binding
        .bind_registered(
            &DeviceNodeId::new("bar-watch-alpha").unwrap(),
            DeviceId::new(40),
            alpha.clone(),
            &mut grants,
        )
        .unwrap();
    let _beta_lease = binding
        .bind_registered(
            &DeviceNodeId::new("bar-watch-beta").unwrap(),
            DeviceId::new(41),
            beta.clone(),
            &mut grants,
        )
        .unwrap();
    for bdf in [alpha_bdf, beta_bdf] {
        binding
            .write_config(bdf, ConfigOffset::new(4).unwrap(), AccessWidth::Word, 0x2)
            .unwrap();
    }
    alpha.fail_callbacks.store(true, Ordering::Release);
    alpha.gate_callbacks.store(true, Ordering::Release);

    let target = 0xc010_0000;
    let alpha_binding = Arc::clone(&binding);
    let pending = thread::spawn(move || {
        alpha_binding.write_config(
            alpha_bdf,
            ConfigOffset::new(0x10).unwrap(),
            AccessWidth::Dword,
            target,
        )
    });
    callback_gate.entered.wait();

    for candidate in [alpha_gpa, target] {
        binding
            .write_config(
                beta_bdf,
                ConfigOffset::new(0x10).unwrap(),
                AccessWidth::Dword,
                candidate,
            )
            .unwrap();
        assert_eq!(
            root.read_config(
                beta_bdf,
                ConfigOffset::new(0x10).unwrap(),
                AccessWidth::Dword
            )
            .unwrap(),
            beta_gpa
        );
    }
    assert_eq!(
        root.read_config(
            alpha_bdf,
            ConfigOffset::new(0x10).unwrap(),
            AccessWidth::Dword
        )
        .unwrap(),
        alpha_gpa
    );
    assert_eq!(
        root.resolve_bar(alpha_gpa, AccessWidth::Byte)
            .unwrap()
            .bdf(),
        alpha_bdf
    );
    assert_eq!(
        root.resolve_bar(beta_gpa, AccessWidth::Byte).unwrap().bdf(),
        beta_bdf
    );
    assert!(root.resolve_bar(target, AccessWidth::Byte).is_none());
    assert!(beta.relocations.lock_irqsave().is_empty());

    callback_gate.release.wait();
    assert!(pending.join().unwrap().is_err());
    assert_eq!(
        root.read_config(
            alpha_bdf,
            ConfigOffset::new(0x10).unwrap(),
            AccessWidth::Dword
        )
        .unwrap(),
        alpha_gpa
    );
    assert_eq!(
        root.read_config(
            beta_bdf,
            ConfigOffset::new(0x10).unwrap(),
            AccessWidth::Dword
        )
        .unwrap(),
        beta_gpa
    );
    assert_eq!(
        root.resolve_bar(alpha_gpa, AccessWidth::Byte)
            .unwrap()
            .bdf(),
        alpha_bdf
    );
    assert_eq!(
        root.resolve_bar(beta_gpa, AccessWidth::Byte).unwrap().bdf(),
        beta_bdf
    );
    assert!(root.resolve_bar(target, AccessWidth::Byte).is_none());
}

#[test]
fn prepared_delayed_config_write_keeps_committed_images_until_published() {
    let function_id = DeviceNodeId::new("prepared-delayed-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let function = delayed_bar_watch_function();
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(41),
            function.clone(),
            &mut grants,
        )
        .unwrap();

    let command_offset = ConfigOffset::new(4).unwrap();
    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    // Binding itself reports the power-on Command snapshot once.
    let bound_commands = function.commands.lock_irqsave().len();
    let committed_bar = root
        .read_config(bdf, bar_offset, AccessWidth::Dword)
        .unwrap();

    // Preparing a delayed Command write describes both snapshots and publishes
    // neither the Command bytes nor the decode route.
    let prepared = {
        let writer = root.config_write_lock(bdf).unwrap().lock();
        let prepared = binding
            .prepare_config_write(bdf, command_offset, AccessWidth::Word, 0x2)
            .unwrap();
        drop(writer);
        prepared
    };
    let PciConfigWriteOutcome::Delayed(intent) = prepared else {
        panic!("a delayed-commit endpoint must produce an owned intent");
    };
    assert_eq!(intent.route().device_id(), DeviceId::new(41));
    let PciConfigWriteChange::Command {
        committed,
        candidate,
    } = intent.change()
    else {
        panic!("expected a Command transition description");
    };
    assert!(!committed.memory_space_enable());
    assert!(candidate.memory_space_enable());
    assert!(!candidate.bus_master_enable());
    assert!(intent.recheck().is_ok());
    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0
    );
    assert!(root.resolve_bar(bar_gpa, AccessWidth::Byte).is_none());
    assert_eq!(function.commands.lock_irqsave().len(), bound_commands);
    assert!(function.relocations.lock_irqsave().is_empty());

    // Publication stays the owner's decision; the root then publishes the
    // reserved bytes and decode route without touching the endpoint.
    intent.commit().unwrap();
    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0x2
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );
    assert_eq!(function.commands.lock_irqsave().len(), bound_commands);

    // A pending BAR relocation keeps the committed readback and decode window.
    let candidate_gpa = 0xc008_0000;
    let intent = prepare_delayed_bar_write(&binding, &root, bdf, candidate_gpa);
    let PciConfigWriteChange::Bar {
        bar,
        committed,
        candidate,
        revision,
    } = intent.change()
    else {
        panic!("expected a BAR transition description");
    };
    assert_eq!(bar, PciBarIndex::new(0).unwrap());
    assert_eq!(committed, bar_gpa);
    assert_eq!(candidate, candidate_gpa);
    assert!(revision > PciBarRevision::initial());
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        committed_bar
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );
    assert!(root.resolve_bar(candidate_gpa, AccessWidth::Byte).is_none());
    assert!(function.relocations.lock_irqsave().is_empty());

    // Dropping an unpublished intent cancels its reservation, so the committed
    // readback stays and the next transition starts from the same config.
    drop(intent);
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        committed_bar
    );
    let next = prepare_delayed_bar_write(&binding, &root, bdf, candidate_gpa);
    let PciConfigWriteChange::Bar {
        revision: next_revision,
        ..
    } = next.change()
    else {
        panic!("expected a BAR transition description");
    };
    assert_ne!(next_revision, revision);
}

#[test]
fn prepared_delayed_config_write_is_movable_and_releases_the_config_writer() {
    let function_id = DeviceNodeId::new("movable-delayed-endpoint").unwrap();
    let (binding, root, bdf, _bar_gpa) = bar_watch_binding(&function_id);
    let function = delayed_bar_watch_function();
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(42),
            function.clone(),
            &mut grants,
        )
        .unwrap();

    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let candidate_gpa = 0xc008_0000;
    let (prepared_sender, prepared_receiver) = mpsc::channel();
    let prepare_binding = Arc::clone(&binding);
    let prepare_root = Arc::clone(&root);
    let preparer = thread::spawn(move || {
        let writer = prepare_root.config_write_lock(bdf).unwrap().lock();
        let prepared = prepare_binding
            .prepare_config_write(bdf, bar_offset, AccessWidth::Dword, candidate_gpa)
            .unwrap();
        prepared_sender.send(prepared).unwrap();
        drop(writer);
    });
    let PciConfigWriteOutcome::Delayed(intent) = prepared_receiver
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
    else {
        panic!("a delayed-commit endpoint must produce an owned intent");
    };
    preparer.join().unwrap();
    assert!(intent.recheck().is_ok());

    // The intent retains no config writer: another writer takes this
    // function's lock while the reservation is still pending.
    let (locked_sender, locked_receiver) = mpsc::channel();
    let writer_root = Arc::clone(&root);
    let competing_writer = thread::spawn(move || {
        let writer = writer_root.config_write_lock(bdf).unwrap().lock();
        locked_sender.send(()).unwrap();
        drop(writer);
    });
    locked_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("a pending intent must not retain the config writer");
    competing_writer.join().unwrap();

    // With the lock free, only the intent's reservation rejects a competing
    // transition of the same function.
    {
        let writer = root.config_write_lock(bdf).unwrap().lock();
        assert!(matches!(
            binding.prepare_config_write(bdf, bar_offset, AccessWidth::Dword, candidate_gpa),
            Err(DeviceError::ResourceBusy { .. })
        ));
        drop(writer);
    }

    // Whichever execution context publishes the intent still owns the root's
    // reservation.
    intent.commit().unwrap();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        candidate_gpa
    );
    assert!(function.relocations.lock_irqsave().is_empty());
}

#[test]
fn reset_invalidates_prepared_config_writes_without_reusing_identity() {
    let function_id = DeviceNodeId::new("reset-prepared-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let function = delayed_bar_watch_function();
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(43),
            function.clone(),
            &mut grants,
        )
        .unwrap();

    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let committed_bar = root
        .read_config(bdf, bar_offset, AccessWidth::Dword)
        .unwrap();
    assert_eq!(committed_bar, bar_gpa);
    let first_candidate = 0xc008_0000;
    let second_candidate = 0xc010_0000;

    // A reset clears the reservation a prepared intent still owns.
    let stale = prepare_delayed_bar_write(&binding, &root, bdf, first_candidate);
    let PciConfigWriteChange::Bar {
        revision: stale_revision,
        ..
    } = stale.change()
    else {
        panic!("expected a BAR transition description");
    };
    binding.reset().unwrap();
    assert!(matches!(
        stale.recheck(),
        Err(PciError::ConfigTransitionExpired { .. })
    ));

    // The reset generation gets a fresh revision, and the stale intent cannot
    // publish into it.
    let fresh = prepare_delayed_bar_write(&binding, &root, bdf, second_candidate);
    let PciConfigWriteChange::Bar {
        revision: fresh_revision,
        ..
    } = fresh.change()
    else {
        panic!("expected a BAR transition description");
    };
    assert_ne!(fresh_revision, stale_revision);
    assert!(matches!(
        stale.commit(),
        Err(PciError::ConfigTransitionExpired { .. })
    ));
    assert!(fresh.recheck().is_ok());
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        committed_bar
    );
    fresh.commit().unwrap();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        second_candidate
    );

    // A stale cancellation must leave a later reservation alone as well.
    let stale = prepare_delayed_bar_write(&binding, &root, bdf, first_candidate);
    binding.reset().unwrap();
    let fresh = prepare_delayed_bar_write(&binding, &root, bdf, second_candidate);
    drop(stale);
    assert!(fresh.recheck().is_ok());
    fresh.commit().unwrap();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        second_candidate
    );
}

#[test]
fn delayed_command_write_with_context_stays_inside_the_authenticated_route() {
    let function_id = DeviceNodeId::new("authenticated-delayed-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let function = delayed_bar_watch_function();
    let mut grants = Vec::new();
    let _lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(44),
            function.clone(),
            &mut grants,
        )
        .unwrap();
    let bound_commands = function.commands.lock_irqsave().len();
    let command_offset = ConfigOffset::new(4).unwrap();

    let mut context = RecordingRoutedContext::new(DeviceId::new(44));
    binding
        .write_config_with_context(bdf, command_offset, AccessWidth::Word, 0x2, &mut context)
        .unwrap();

    // The endpoint ran inside the caller's routed context, and the reserved
    // Command only became visible after that callback accepted it.
    assert_eq!(context.routed_entries, 1);
    assert_eq!(function.commands.lock_irqsave().len(), bound_commands + 1);
    assert_eq!(
        root.read_config(bdf, command_offset, AccessWidth::Word)
            .unwrap(),
        0x2
    );
    assert_eq!(
        root.resolve_bar(bar_gpa, AccessWidth::Byte).unwrap().bdf(),
        bdf
    );
}

#[test]
fn paused_root_keeps_a_prepared_intent_while_reset_and_rebind_expire_it() {
    let function_id = DeviceNodeId::new("paused-prepared-endpoint").unwrap();
    let (binding, root, bdf, _bar_gpa) = bar_watch_binding(&function_id);
    let function = delayed_bar_watch_function();
    let mut grants = Vec::new();
    let lease = binding
        .bind_registered(
            &function_id,
            DeviceId::new(45),
            function.clone(),
            &mut grants,
        )
        .unwrap();
    let old_generation = lease.token.binding_generation();
    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let candidate = 0xc008_0000;

    // The designed publication order is pause, then publish. Closing admissions
    // drains endpoint work in place without changing the binding or its epoch,
    // so the intent still describes the same root state and can be published.
    let intent = prepare_delayed_bar_write(&binding, &root, bdf, candidate);
    binding.router.close_admissions_and_drain().unwrap();
    assert!(intent.recheck().is_ok());
    intent.commit().unwrap();
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        candidate
    );
    binding.router.open_admissions();

    // A reset replaces the route epoch and drops the reservation.
    let stale = prepare_delayed_bar_write(&binding, &root, bdf, candidate);
    binding.reset().unwrap();
    assert!(matches!(
        stale.recheck(),
        Err(PciError::ConfigTransitionExpired { .. })
    ));
    assert!(matches!(
        stale.commit(),
        Err(PciError::ConfigTransitionExpired { .. })
    ));

    // An unbind removes the route a later intent was prepared against, so that
    // intent cannot publish into the unbound root. Its rejected publication
    // cancels the reservation, which is what then lets the function be bound
    // again.
    let stale = prepare_delayed_bar_write(&binding, &root, bdf, candidate);
    drop(lease);
    assert!(matches!(
        stale.recheck(),
        Err(PciError::ConfigTransitionExpired { .. })
    ));
    assert!(matches!(
        stale.commit(),
        Err(PciError::ConfigTransitionExpired { .. })
    ));

    let rebound = binding
        .bind_registered(
            &function_id,
            DeviceId::new(46),
            delayed_bar_watch_function(),
            &mut grants,
        )
        .unwrap();
    assert_ne!(rebound.token.binding_generation(), old_generation);
    // The rebound root still accepts a fresh intent for the same function.
    assert!(
        binding
            .prepare_config_write(bdf, bar_offset, AccessWidth::Dword, candidate)
            .is_ok()
    );
}

/// An endpoint that delays its config commit and hands publication to the VM
/// control owner, while keeping [`BarWatchFunction`]'s observation helpers.
struct ControlOwnedBarWatch {
    inner: Arc<BarWatchFunction>,
    delays_commit: bool,
    defers_to_control: bool,
}

impl ControlOwnedBarWatch {
    fn new(inner: Arc<BarWatchFunction>, delays_commit: bool, defers_to_control: bool) -> Self {
        Self {
            inner,
            delays_commit,
            defers_to_control,
        }
    }
}

impl Device for ControlOwnedBarWatch {
    fn name(&self) -> &str {
        "control-owned-bar-watch"
    }

    fn resources(&self) -> &[Resource] {
        &[]
    }

    fn read(&self, _access: &DeviceAccess, _context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        Err(DeviceError::NotFound)
    }

    fn write(
        &self,
        _access: &DeviceAccess,
        _value: u64,
        _context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        Err(DeviceError::NotFound)
    }
}

impl PciFunction for ControlOwnedBarWatch {
    fn requires_delayed_config_commit(&self) -> bool {
        self.delays_commit
    }

    fn defers_config_commit_to_control(&self) -> bool {
        self.defers_to_control
    }

    fn read_bar(
        &self,
        access: PciBarAccess,
        context: &mut dyn PciEndpointContext,
    ) -> DeviceResult<u64> {
        self.inner.read_bar(access, context)
    }

    fn write_bar(
        &self,
        access: PciBarAccess,
        value: u64,
        context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.inner.write_bar(access, value, context)
    }

    fn command_changed(
        &self,
        command: PciCommandState,
        context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.inner.command_changed(command, context)
    }

    fn notify_bar_relocated(
        &self,
        bar: PciBarIndex,
        new_gpa: u64,
        revision: PciBarRevision,
    ) -> DeviceResult {
        self.inner.notify_bar_relocated(bar, new_gpa, revision)
    }
}

/// Binds one endpoint and returns the observed function behind it.
fn bind_control_owned_endpoint(
    function_id: &DeviceNodeId,
    binding: &Arc<PciRootBinding>,
    device: DeviceId,
    delays_commit: bool,
    defers_to_control: bool,
    grants: &mut Vec<axdevice_base::RoutedDeviceGrant>,
) -> Result<(Arc<BarWatchFunction>, PciBindingLease), crate::DeviceManagerError> {
    let watched = delayed_bar_watch_function();
    let function = Arc::new(ControlOwnedBarWatch::new(
        watched.clone(),
        delays_commit,
        defers_to_control,
    ));
    binding
        .bind_registered(function_id, device, function, grants)
        .map(|lease| (watched, lease))
}

#[test]
fn a_control_publication_route_must_delay_its_config_commit() {
    let function_id = DeviceNodeId::new("incoherent-control-endpoint").unwrap();
    let (binding, _root, _bdf, _bar_gpa) = bar_watch_binding(&function_id);
    let mut grants = Vec::new();
    let refused = bind_control_owned_endpoint(
        &function_id,
        &binding,
        DeviceId::new(73),
        false,
        true,
        &mut grants,
    );
    assert!(
        matches!(
            refused,
            Err(crate::DeviceManagerError::InvalidConfig { .. })
        ),
        "a route that publishes immediately cannot hand transitions over"
    );
}

/// Registers one ECAM frontend as the runtime's owned config target.
fn register_ecam(runtime: &mut crate::DeviceRuntime, binding: &Arc<PciRootBinding>) {
    let mut bundle = crate::DeviceBundle::new();
    bundle
        .add_pci_ecam_config(config_frontend(binding))
        .expect("a bundle declares at most one ECAM target");
    runtime
        .register_bundle(bundle)
        .expect("the ECAM frontend registers like any other device");
}

fn delayed_bar_access(bdf: PciBdf) -> DeviceAccess {
    ecam_access(
        bdf,
        ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap(),
        AccessWidth::Dword,
    )
}

#[test]
fn the_runtime_returns_an_owned_transition_from_the_selected_ecam_device() {
    let function_id = DeviceNodeId::new("runtime-owned-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let mut runtime = crate::DeviceRuntime::empty();
    register_ecam(&mut runtime, &binding);
    let (watched, _lease) = bind_control_owned_endpoint(
        &function_id,
        &binding,
        DeviceId::new(81),
        true,
        true,
        runtime.routed_grants_for_test(),
    )
    .unwrap();
    let access = delayed_bar_access(bdf);
    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let candidate = 0xc008_0000;

    // The write returns the prepared transition directly from the device this
    // access selected; nothing is published and the endpoint is not notified.
    let owned = match runtime.try_write(&access, candidate, None).unwrap() {
        crate::DeviceWriteOutcome::OwnedConfig(pending) => pending,
        other => panic!("the selected ECAM device must return its transition: {other:?}"),
    };
    assert_eq!(owned.bdf(), bdf);
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        bar_gpa
    );
    assert!(watched.relocations.lock_irqsave().is_empty());

    // The same address cannot prepare a second transition while the first is
    // still owned by its caller.
    assert!(matches!(
        runtime.try_write(&access, candidate, None),
        Err(crate::DeviceManagerError::Access {
            source: DeviceError::ResourceBusy { .. },
            ..
        })
    ));

    // Dropping the owned value cancels the reservation and leaves the previous
    // state in effect, so the same address accepts a fresh transition.
    drop(owned);
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        bar_gpa
    );
    assert!(matches!(
        runtime.try_write(&access, candidate, None),
        Ok(crate::DeviceWriteOutcome::OwnedConfig(_))
    ));
}

#[test]
fn concurrent_writes_to_one_address_produce_exactly_one_owner() {
    let function_id = DeviceNodeId::new("runtime-concurrent-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let mut runtime = crate::DeviceRuntime::empty();
    register_ecam(&mut runtime, &binding);
    let (_watched, _lease) = bind_control_owned_endpoint(
        &function_id,
        &binding,
        DeviceId::new(82),
        true,
        true,
        runtime.routed_grants_for_test(),
    )
    .unwrap();
    let runtime = Arc::new(runtime);
    let start = Arc::new(Barrier::new(2));
    let (sender, receiver) = mpsc::channel();
    let candidate = 0xc008_0000;
    let mut workers = Vec::new();
    for _ in 0..2 {
        let runtime = Arc::clone(&runtime);
        let start = Arc::clone(&start);
        let sender = sender.clone();
        workers.push(thread::spawn(move || {
            start.wait();
            let outcome = runtime.try_write(&delayed_bar_access(bdf), candidate, None);
            sender.send(outcome).expect("the collector stays alive");
        }));
    }
    drop(sender);
    let outcomes = receiver.iter().collect::<Vec<_>>();
    for worker in workers {
        worker.join().unwrap();
    }

    // Whatever the interleaving, one write owns the transition and the other is
    // refused against that live reservation.
    let owned = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Ok(crate::DeviceWriteOutcome::OwnedConfig(_))))
        .count();
    let refused = outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                Err(crate::DeviceManagerError::Access {
                    source: DeviceError::ResourceBusy { .. },
                    ..
                })
            )
        })
        .count();
    assert_eq!((owned, refused), (1, 1));
    assert_eq!(
        root.read_config(
            bdf,
            ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap(),
            AccessWidth::Dword
        )
        .unwrap(),
        bar_gpa
    );

    // The single owner is still held by the collector; dropping it releases the
    // reservation.
    drop(outcomes);
    assert!(matches!(
        runtime.try_write(&delayed_bar_access(bdf), candidate, None),
        Ok(crate::DeviceWriteOutcome::OwnedConfig(_))
    ));
}

#[test]
fn a_route_without_control_publication_is_delivered_by_the_runtime_write() {
    let function_id = DeviceNodeId::new("runtime-synchronous-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let mut runtime = crate::DeviceRuntime::empty();
    register_ecam(&mut runtime, &binding);
    let (watched, _lease) = bind_control_owned_endpoint(
        &function_id,
        &binding,
        DeviceId::new(83),
        true,
        false,
        runtime.routed_grants_for_test(),
    )
    .unwrap();
    let access = delayed_bar_access(bdf);
    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let candidate = 0xc008_0000;

    // This route publishes through the synchronous consumer, so the runtime
    // write completes it and returns no owned value.
    assert!(matches!(
        runtime.try_write(&access, candidate, None).unwrap(),
        crate::DeviceWriteOutcome::Complete
    ));
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        candidate
    );
    assert_eq!(watched.relocations.lock_irqsave().len(), 1);
    assert_ne!(bar_gpa, candidate);
}

/// A caller whose context cannot enter a routed device context.
///
/// The [`DeviceContext`] default denies [`DeviceContext::with_routed_device`],
/// which is the proof a config handoff requires and this caller lacks.
struct UnroutedContext {
    device: DeviceId,
}

impl DeviceContext for UnroutedContext {
    fn device_id(&self) -> DeviceId {
        self.device
    }
}

#[test]
fn synchronous_config_apis_never_publish_a_control_owned_transition() {
    let function_id = DeviceNodeId::new("runtime-refused-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let mut runtime = crate::DeviceRuntime::empty();
    register_ecam(&mut runtime, &binding);
    let device = DeviceId::new(84);
    let (watched, _lease) = bind_control_owned_endpoint(
        &function_id,
        &binding,
        device,
        true,
        true,
        runtime.routed_grants_for_test(),
    )
    .unwrap();
    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let candidate = 0xc008_0000;

    // A refusal must leave the committed config, the decode route, and the
    // endpoint untouched, and must release the reservation it prepared: the real
    // runtime dispatch still returns the transition from the same address.
    let assert_refused_without_retaining = |runtime: &crate::DeviceRuntime| {
        assert_eq!(
            root.read_config(bdf, bar_offset, AccessWidth::Dword)
                .unwrap(),
            bar_gpa
        );
        assert!(watched.relocations.lock_irqsave().is_empty());
        match runtime
            .try_write(&delayed_bar_access(bdf), candidate, None)
            .unwrap()
        {
            crate::DeviceWriteOutcome::OwnedConfig(pending) => assert_eq!(pending.bdf(), bdf),
            other => panic!("the selected ECAM device must still return its transition: {other:?}"),
        }
    };

    // The plain consumer refuses before the endpoint is notified.
    assert!(matches!(
        binding.write_config(bdf, bar_offset, AccessWidth::Dword, candidate),
        Err(DeviceError::InvalidState { .. })
    ));
    assert_refused_without_retaining(&runtime);

    // The authenticated consumer refuses before its route is entered, so no
    // notification can run inside the caller's context either.
    let mut context = RecordingRoutedContext::new(device);
    assert!(matches!(
        binding.write_config_with_context(
            bdf,
            bar_offset,
            AccessWidth::Dword,
            candidate,
            &mut context
        ),
        Err(DeviceError::InvalidState { .. })
    ));
    assert_eq!(
        context.routed_entries, 0,
        "a refused handoff must not enter the caller's routed context"
    );
    assert_refused_without_retaining(&runtime);

    // The direct root API cannot publish it either: the same commit boundary
    // refuses, so no root config, route, or reservation is published.
    assert!(matches!(
        root.write_config(bdf, bar_offset, AccessWidth::Dword, candidate),
        Err(PciError::ConfigTransitionInProgress { .. })
    ));
    assert_refused_without_retaining(&runtime);

    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        bar_gpa
    );
    assert!(watched.relocations.lock_irqsave().is_empty());
}

#[test]
fn a_handoff_requires_the_selected_route_to_enter_its_grant() {
    let function_id = DeviceNodeId::new("handoff-authenticated-endpoint").unwrap();
    let (binding, root, bdf, bar_gpa) = bar_watch_binding(&function_id);
    let device = DeviceId::new(85);
    let mut grants = Vec::new();
    let (watched, _lease) =
        bind_control_owned_endpoint(&function_id, &binding, device, true, true, &mut grants)
            .unwrap();
    let bar_offset = ConfigOffset::new(DELAYED_BAR_OFFSET).unwrap();
    let candidate = 0xc008_0000;

    // A caller that cannot enter the recorded route receives no owned
    // transition, and the prepared reservation is cancelled.
    let mut unrouted = UnroutedContext { device };
    assert!(matches!(
        binding.write_config_with_context_owned(
            bdf,
            bar_offset,
            AccessWidth::Dword,
            candidate,
            &mut unrouted
        ),
        Err(DeviceError::Unsupported { .. })
    ));
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        bar_gpa
    );
    assert!(watched.relocations.lock_irqsave().is_empty());

    // The same handoff through a context that enters the recorded route returns
    // the transition, still without notifying the endpoint.
    let mut admitted = RecordingRoutedContext::new(device);
    let owned = binding
        .write_config_with_context_owned(
            bdf,
            bar_offset,
            AccessWidth::Dword,
            candidate,
            &mut admitted,
        )
        .unwrap()
        .expect("an opted-in route hands its transition to the caller");
    assert_eq!(owned.bdf(), bdf);
    assert_eq!(admitted.routed_entries, 1);
    assert_eq!(
        root.read_config(bdf, bar_offset, AccessWidth::Dword)
            .unwrap(),
        bar_gpa
    );
    assert!(watched.relocations.lock_irqsave().is_empty());

    // Dropping the owned value cancelled the reservation, so the same address
    // accepts a fresh transition.
    drop(owned);
    assert!(matches!(
        binding.write_config_with_context_owned(
            bdf,
            bar_offset,
            AccessWidth::Dword,
            candidate,
            &mut admitted
        ),
        Ok(Some(_))
    ));
}
