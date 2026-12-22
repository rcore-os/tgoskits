//! Real-kernel lifecycle regressions sharing the vCPU runtime QEMU boot.

use std::{
    sync::{Mutex, Weak, atomic::AtomicUsize},
    time::{Duration, Instant},
};

use axvm_types::MappingFlags;

use super::*;
use crate::{
    GuestRange, OwnedRamUpdate, StopReason, VmCreatePlan, VmHandle, VmManager,
    boot::{BootImageProvider, init_guest_boot_resources, prepare_guest_boot},
    config::{
        AxVCpuConfig, AxVMConfig, AxVMConfigParams, HostAddressAssignment, PhysCpuList,
        VMImageConfig,
    },
};

const FAILED_VM: usize = 99;
const FAILED_PREPARATION_VM: usize = 103;
const ENTRY: usize = 0x4000_0000;
const MAILBOX: usize = ENTRY + 0x1000;
static FAIL_PREPARATION: AtomicBool = AtomicBool::new(false);
static FAIL_START: AtomicBool = AtomicBool::new(false);
static FAIL_BEFORE_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static FAILED_SIGNALS: Mutex<Option<Weak<RunSignals>>> = Mutex::new(None);
const MANAGED_VM: usize = 105;
const MIXED_VM: usize = 106;

struct ManagedFixture {
    owners: [Arc<ControlledStop>; 2],
    unknown: bool,
    mapping_base: u64,
}

static MANAGED_FIXTURE: Mutex<Option<ManagedFixture>> = Mutex::new(None);

/// A controlled device result, not a DMA engine or a guest-visible workload.
struct ControlledStop {
    ready: AtomicBool,
    stopped: AtomicBool,
    stop_calls: AtomicUsize,
}

impl ControlledStop {
    fn new(ready: bool) -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(ready),
            stopped: AtomicBool::new(false),
            stop_calls: AtomicUsize::new(0),
        })
    }

    fn stop_calls(&self) -> usize {
        self.stop_calls.load(Ordering::Acquire)
    }
}

impl axdevice::DeviceLifecycle for ControlledStop {
    fn reset(&self) -> axdevice::DeviceManagerResult {
        unreachable!("this fixture never resets a host assignment")
    }

    fn suspend(&self) -> axdevice::DeviceManagerResult {
        unreachable!("this fixture never suspends a host assignment")
    }

    fn resume(&self) -> axdevice::DeviceManagerResult {
        unreachable!("this fixture never resumes a host assignment")
    }

    fn stop(&self) -> axdevice::DeviceManagerResult {
        self.stop_calls.fetch_add(1, Ordering::AcqRel);
        if !self.ready.load(Ordering::Acquire) {
            return Err(axdevice::DeviceManagerError::InvalidState {
                operation: "test managed stop",
                detail: "stop not confirmed yet".into(),
            });
        }
        assert!(
            !self.stopped.swap(true, Ordering::AcqRel),
            "a terminally stopped owner must not be stopped again"
        );
        Ok(())
    }
}

fn managed_node(
    id: axdevice::DeviceNodeId,
    _request: &axvmconfig::VirtualDeviceRequest,
    _context: &crate::DeviceInstantiationContext,
) -> Result<axdevice::DeviceNodeSpec, crate::ConfiguredDeviceError> {
    use axdevice::{
        DeviceNodeSpec, DeviceRequirements, HostDmaCapability, HostMappingOwner,
        HostPassthroughMapping, ResourceRequest, ResourceSlot,
    };

    let (owners, unknown, mapping_base) = {
        let fixture = MANAGED_FIXTURE.lock().unwrap();
        let fixture = fixture.as_ref().expect("managed fixture");
        (
            fixture.owners.clone(),
            fixture.unknown,
            fixture.mapping_base,
        )
    };
    // An unused virtio-mmio slot in the existing QEMU fixture. The guest never
    // accesses this page and the controlled owners never issue physical DMA.
    let mapping = HostPassthroughMapping::new(mapping_base, mapping_base, 0x1000).unwrap();
    let mut assignments: Vec<_> = owners
        .into_iter()
        .enumerate()
        .map(|(index, owner)| {
            // SAFETY: this fixture exclusively reserves the QEMU slot above
            // for this node, and each handle is a controlled stop result that
            // owns neither the host mapping nor physical DMA.
            unsafe {
                HostMappingOwner::unmanaged(format!("controlled-{index}"), mapping)
                    .with_dma_capability(HostDmaCapability::Managed(owner))
            }
        })
        .collect();
    if unknown {
        assignments.push(HostMappingOwner::unmanaged("controlled-unknown", mapping));
    }
    let requirements = DeviceRequirements::new()
        .with_mmio(
            ResourceSlot::new("registers").unwrap(),
            mapping.length(),
            1,
            ResourceRequest::Fixed(mapping.guest_base()),
        )
        .unwrap();
    // SAFETY: this fixture exclusively reserves the unused QEMU slot above.
    // Both owners are controlled stop results with no physical DMA activity.
    Ok(unsafe {
        DeviceNodeSpec::host_passthrough(id, requirements).with_host_mapping(mapping, assignments)
    })
}

pub(super) fn after_boot_mappings(owner: &Owner) -> AxVmResult {
    if owner.vm.id() == FAILED_PREPARATION_VM && FAIL_PREPARATION.swap(false, Ordering::AcqRel) {
        return Err(AxVmError::invalid_state(
            "test stage-2 preparation",
            "injected failure after populating the inactive root",
        ));
    }
    Ok(())
}

pub(super) fn after_start(owner: &Owner) -> AxVmResult {
    if owner.vm.id() == FAILED_VM && FAIL_START.swap(false, Ordering::AcqRel) {
        let run = owner.run.as_ref().expect("fault after vCPU startup");
        assert!(run.participants.values().all(|member| member.started));
        *FAILED_SIGNALS.lock().unwrap() = Some(Arc::downgrade(&run.signals));
        return Err(AxVmError::invalid_state(
            "test startup",
            "injected failure after vCPU startup",
        ));
    }
    Ok(())
}

pub(super) fn before_retained_shutdown(owner: &mut Owner) {
    if owner.vm.id() == 102 && FAIL_BEFORE_SHUTDOWN.swap(false, Ordering::AcqRel) {
        // A failed CPU_ON transfer can mark the run failed before queueing
        // execution cleanup. Its other vCPUs still need to be joined.
        owner.record_failure(AxVmError::invalid_state(
            "test CPU_ON cleanup",
            "injected failure before execution shutdown",
        ));
    }
}

// Position-independent, stackless guest. CPU0 starts CPU1 when requested,
// publishes readiness in RAM and invokes PSCI SYSTEM_RESET on host command.
// The second CPU keeps executing until the lifecycle owner stops the whole VM.
core::arch::global_asm!(
    ".pushsection .rodata.axvm_lifecycle_guest, \"a\"",
    ".balign 4",
    ".global axvm_lifecycle_guest_start",
    "axvm_lifecycle_guest_start:",
    "mov x4, #2", // Patched to the requested CPU count in Images::read_file.
    "cmp x4, #1",
    "b.eq 1f",
    "mov x0, #3",
    "movk x0, #0xc400, lsl #16", // PSCI CPU_ON (64-bit).
    "mov x1, #1",
    "adr x2, 2f",
    "mov x3, #0",
    "hvc #0",
    "1: mov x5, #0",
    "b 3f",
    "2: mov x5, #1",
    "3: mov x6, #0x1000",
    "movk x6, #0x4000, lsl #16",
    "mov w7, #1",
    "add x8, x6, x5, lsl #2",
    "stlr w7, [x8]",
    "cbnz x5, 5f",
    "add x8, x6, #8",
    "4: ldar w7, [x8]",
    "cbz w7, 4b",
    "mov w0, #9",
    "movk w0, #0x8400, lsl #16", // PSCI SYSTEM_RESET.
    "hvc #0",
    "str w7, [x6, #12]", // A nonreturning reset must never reach this store.
    "5: b 5b",
    ".global axvm_lifecycle_guest_end",
    "axvm_lifecycle_guest_end:",
    ".popsection",
);

struct Images(usize);

impl BootImageProvider for Images {
    fn read_file(&self, _path: &str) -> AxVmResult<Vec<u8>> {
        unsafe extern "C" {
            static axvm_lifecycle_guest_start: u8;
            static axvm_lifecycle_guest_end: u8;
        }
        let start = core::ptr::addr_of!(axvm_lifecycle_guest_start);
        let end = core::ptr::addr_of!(axvm_lifecycle_guest_end);
        let length = end.addr() - start.addr();
        // SAFETY: both labels delimit the single immutable assembly section
        // above, retained by these references for the host kernel lifetime.
        // Copying its initialized bytes does not execute or modify host code.
        let mut image = unsafe { core::slice::from_raw_parts(start, length) }.to_vec();
        let cpu_count_instruction = 0xd280_0004 | ((self.0 as u32) << 5);
        image[..4].copy_from_slice(&cpu_count_instruction.to_le_bytes());
        Ok(image)
    }
}

fn create_plan(id: usize, cpus: usize, mmio_page: Option<usize>) -> VmCreatePlan {
    init_guest_boot_resources();
    let images = Arc::new(Images(cpus));
    let cpu_ids = (0..cpus).collect::<Vec<_>>();
    let guest = axvmconfig::GuestConfig::from_toml(&format!(
        "[base]\nid = {id}\nname = 'lifecycle-dma'\nguest_type = 'virtualized'\ncpu_num = \
         {cpus}\nphys_cpu_ids = {cpu_ids:?}\n[kernel]\nkernel_path = 'loop.bin'\nentry_point = \
         {ENTRY}\nkernel_load_addr = {ENTRY}\ndtb_load_addr = 0x40e00000\nmemory_regions = [{{ \
         gpa = {ENTRY}, size = 0x01000000 }}]\n"
    ))
    .unwrap();
    let mut catalog = crate::ConfiguredDeviceCatalog::new();
    crate::machine::register_devices(&mut catalog).unwrap();
    let virtual_device_requests = if id == MANAGED_VM || id == MIXED_VM {
        catalog
            .register(
                "lifecycle-tests",
                crate::ConfiguredModelRegistration {
                    model: "controlled-stop",
                    create: managed_node,
                },
            )
            .unwrap();
        vec![axvmconfig::VirtualDeviceRequest {
            id: "controlled-stop".into(),
            model: "controlled-stop".into(),
            options: Default::default(),
        }]
    } else {
        Vec::new()
    };
    let mut config = AxVMConfig::new(AxVMConfigParams {
        id,
        name: guest.base.name.clone(),
        phys_cpu_ls: PhysCpuList::new(cpus, Some((0..cpus).collect()), None),
        cpu_config: AxVCpuConfig {
            bsp_entry: ENTRY.into(),
            ap_entry: ENTRY.into(),
        },
        image_config: VMImageConfig {
            kernel_load_gpa: ENTRY.into(),
            loaded_from_filesystem: true,
            dtb_load_gpa: Some(0x40e0_0000.into()),
            ..Default::default()
        },
        memory_regions: guest.kernel.memory_regions.clone(),
        // Each retained VM owns a different page of empty virtio-mmio slots
        // for the rest of this shared QEMU boot.
        pass_through_addresses: mmio_page
            .into_iter()
            .map(|base_gpa| HostAddressAssignment {
                base_gpa,
                length: 0x1000,
            })
            .collect(),
        virtual_device_catalog: Arc::new(catalog),
        virtual_device_requests,
        ..Default::default()
    });
    let boot = prepare_guest_boot(&mut config, guest, &*images).unwrap();
    config.set_memory_regions(boot.config().kernel.memory_regions.clone());
    VmCreatePlan {
        config,
        boot,
        images,
        vcpu_schedule_policy: crate::SchedulePolicy::default(),
        cpu_freq_backend: None,
    }
}

fn create(id: usize, cpus: usize, mmio_page: usize) -> (VmManager, VmHandle) {
    let manager = VmManager::new().unwrap();
    let vm = manager
        .create(create_plan(id, cpus, Some(mmio_page)))
        .unwrap()
        .wait()
        .unwrap();
    (manager, vm)
}

fn add_dynamic_grant(vm: &VmHandle, run: RunId) -> GuestRange {
    let range = GuestRange::new(0x5000_0000.into(), 0x1000).unwrap();
    let revision = MemoryRevision { run, sequence: 1 };
    let update =
        OwnedRamUpdate::allocate(revision, range, MappingFlags::READ | MappingFlags::WRITE)
            .unwrap();
    assert_eq!(
        vm.update_owned_ram(update)
            .unwrap()
            .wait()
            .unwrap()
            .sequence(),
        2
    );
    range
}

fn assert_retained(before: &crate::VmSnapshot, after: &crate::VmSnapshot) {
    assert_eq!(
        after.memory.nested_page_table_root,
        before.memory.nested_page_table_root
    );
    assert_eq!(after.memory.total_bytes, before.memory.total_bytes);
    assert_eq!(after.memory.regions.len(), before.memory.regions.len());
    for (old, new) in before.memory.regions.iter().zip(&after.memory.regions) {
        assert_eq!(old.hva, new.hva, "DMA backing was replaced");
    }
    assert!(
        after.vcpu.iter().all(|cpu| cpu.host_base_policy.is_none()),
        "retained run still owns vCPU tasks"
    );
    assert_eq!(after.cpu.running_vcpu_count, 0);
    assert!(matches!(
        after.run_retirement,
        Some(RunRetirement::Retained {
            blocker: crate::HostDmaBlocker::HostMapping { .. }
        })
    ));
}

mod cases {
    use super::*;

    #[axtest::axtest]
    fn managed_stop_retains_backing_until_management_retry_confirms_all_owners() {
        for destroy_retry in [false, true] {
            let pending = ControlledStop::new(false);
            let completed = ControlledStop::new(true);
            *MANAGED_FIXTURE.lock().unwrap() = Some(ManagedFixture {
                owners: [pending.clone(), completed.clone()],
                unknown: false,
                mapping_base: 0x0a00_5000,
            });
            let manager = VmManager::new().unwrap();
            let vm = manager
                .create(create_plan(MANAGED_VM, 1, None))
                .unwrap()
                .wait()
                .unwrap();
            *MANAGED_FIXTURE.lock().unwrap() = None;
            let run = vm.start().unwrap().wait().unwrap();
            let grant = add_dynamic_grant(&vm, run);
            let memory = vm.guest_memory(run).unwrap();
            memory.write_bytes(grant.start(), &[0x5a]).unwrap();
            let before = vm.snapshot();
            assert!(before.memory.nested_page_table_root.is_some());

            assert!(vm.stop(StopReason::Clean).unwrap().wait().is_err());
            let retained = vm.snapshot();
            assert_eq!(retained.state, VmStatus::Stopped);
            assert_eq!(retained.run, Some(run));
            assert_retained(&before, &retained);
            assert!(!pending.stopped.load(Ordering::Acquire));
            assert!(completed.stopped.load(Ordering::Acquire));
            assert_eq!(pending.stop_calls(), 1);
            assert_eq!(completed.stop_calls(), 1);

            // A reset is also a cleanup retry, never permission to replace a
            // root whose remaining device has not confirmed its stop.
            assert!(vm.reset().unwrap().wait().is_err());
            let still_retained = vm.snapshot();
            assert_eq!(still_retained.run, Some(run));
            assert_retained(&before, &still_retained);
            assert_eq!(pending.stop_calls(), 2);
            assert_eq!(completed.stop_calls(), 1);
            assert!(vm.start().unwrap().wait().is_err());

            pending.ready.store(true, Ordering::Release);
            if destroy_retry {
                vm.destroy().unwrap().wait().unwrap();
            } else {
                vm.stop(StopReason::Clean).unwrap().wait().unwrap();
            }
            let released = vm.snapshot();
            assert_eq!(released.run_retirement, Some(RunRetirement::Released));
            // The snapshot keeps reporting the last generation after it retired.
            assert_eq!(released.run, Some(run));
            assert!(released.memory.nested_page_table_root.is_none());
            assert!(released.memory.total_bytes < before.memory.total_bytes);
            assert!(memory.read_bytes(grant.start(), &mut [0]).is_err());
            assert!(pending.stopped.load(Ordering::Acquire));
            assert_eq!(pending.stop_calls(), 3);
            assert_eq!(completed.stop_calls(), 1);
            manager.shutdown().unwrap();
        }
    }

    #[axtest::axtest]
    fn failed_preparation_releases_the_unexposed_stage2_and_host_reservation() {
        let manager = VmManager::new().unwrap();
        let id = FAILED_PREPARATION_VM;
        let page = 0x0a00_4000;
        FAIL_PREPARATION.store(true, Ordering::Release);
        assert!(matches!(
            manager
                .create(create_plan(id, 1, Some(page)))
                .unwrap()
                .wait(),
            Err(AxVmError::InvalidState {
                operation: "test stage-2 preparation",
                ..
            })
        ));
        manager.shutdown().unwrap();

        let manager = VmManager::new().unwrap();
        let replacement = manager
            .create(create_plan(id, 1, Some(page)))
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(replacement.snapshot().state, VmStatus::Ready);
        manager.shutdown().unwrap();
    }

    #[axtest::axtest]
    fn reset_retires_dynamic_grants_and_stop_retires_the_replacement_root() {
        let manager = VmManager::new().unwrap();
        let vm = manager
            .create(create_plan(104, 1, None))
            .unwrap()
            .wait()
            .unwrap();
        let first = vm.start().unwrap().wait().unwrap();
        let old_memory = vm.guest_memory(first).unwrap();
        let range = add_dynamic_grant(&vm, first);
        old_memory.write_bytes(range.start(), &[0x5a]).unwrap();

        let second = vm.reset().unwrap().wait().unwrap();
        assert_ne!(first, second);
        assert!(old_memory.read_bytes(range.start(), &mut [0]).is_err());
        let new_memory = vm.guest_memory(second).unwrap();
        assert!(new_memory.read_bytes(range.start(), &mut [0]).is_err());
        let mut instruction = [0; 4];
        new_memory
            .read_bytes(ENTRY.into(), &mut instruction)
            .unwrap();
        assert_ne!(instruction, [0; 4]);

        vm.stop(StopReason::Clean).unwrap().wait().unwrap();
        let stopped = vm.snapshot();
        assert_eq!(stopped.run_retirement, Some(RunRetirement::Released));
        assert!(stopped.memory.nested_page_table_root.is_none());
        assert!(new_memory.read_bytes(ENTRY.into(), &mut [0]).is_err());
        manager.shutdown().unwrap();
    }

    #[axtest::axtest]
    fn failed_start_joins_execution_and_retains_dma_backing() {
        let (manager, vm) = create(FAILED_VM, 1, 0x0a00_3000);
        let before = vm.snapshot();
        FAIL_START.store(true, Ordering::Release);
        assert!(vm.start().unwrap().wait().is_err());
        let after = vm.snapshot();
        assert_retained(&before, &after);
        let signals = FAILED_SIGNALS
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .upgrade()
            .expect("DMA run retained");
        assert!(signals.interrupts_closed());
        assert!(signals.interrupts_quiet());
        assert_eq!(after.state, VmStatus::Failed);
        assert!(matches!(
            after.last_failure,
            Some(AxVmError::InvalidState {
                operation: "test startup",
                ..
            })
        ));
        assert!(
            vm.destroy().unwrap().wait().is_err(),
            "retained DMA ownership was discarded"
        );
        // The production contract deliberately retains the reservation and
        // backing until host reset. This QEMU boot owns their remaining lifetime.
        std::mem::forget(manager);
    }

    #[axtest::axtest]
    fn guest_reset_stops_all_cpus_and_retains_dma_backing() {
        for (cpus, page) in [(1, 0x0a00_1000), (2, 0x0a00_2000)] {
            let (manager, vm) = create(100 + cpus, cpus, page);
            let run = vm.start().unwrap().wait().unwrap();
            let memory = vm.guest_memory(run).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut ready = [0; 8];
                memory.read_bytes(MAILBOX.into(), &mut ready).unwrap();
                if (0..cpus).all(|cpu| ready[cpu * 4..cpu * 4 + 4] == 1u32.to_le_bytes())
                    && vm.snapshot().cpu.running_vcpu_count == cpus
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "guest CPUs did not start: {:?}",
                    vm.snapshot()
                );
                crate::host::task::yield_now();
            }
            let grant = add_dynamic_grant(&vm, run);
            memory.write_bytes(grant.start(), &[0x5a]).unwrap();
            let before = vm.snapshot();
            assert_eq!(before.cpu.running_vcpu_count, cpus);
            let revoke =
                OwnedRamUpdate::revoke(MemoryRevision { run, sequence: 2 }, grant).unwrap();
            let refused = vm
                .update_owned_ram(revoke)
                .unwrap()
                .wait()
                .expect_err("revocation must be refused while DMA retirement is unproven");
            assert!(vm.pause().unwrap().wait().is_err());
            assert!(vm.reset().unwrap().wait().is_err());
            let unchanged = vm.snapshot();
            assert_eq!(unchanged.run, Some(run));
            assert_eq!(unchanged.state, VmStatus::Running);
            assert_eq!(unchanged.cpu.running_vcpu_count, cpus);
            assert_eq!(
                unchanged.memory.nested_page_table_root,
                before.memory.nested_page_table_root
            );
            let mut backing = [0];
            memory.read_bytes(grant.start(), &mut backing).unwrap();
            assert_eq!(backing, [0x5a]);
            FAIL_BEFORE_SHUTDOWN.store(cpus == 2, Ordering::Release);
            memory
                .write_bytes((MAILBOX + 8).into(), &1u32.to_le_bytes())
                .unwrap();
            while vm.snapshot().state != VmStatus::Stopped {
                assert!(
                    Instant::now() < deadline,
                    "guest reset stranded a partial VM: {:?}",
                    vm.snapshot()
                );
                crate::host::task::yield_now();
            }
            let after = vm.snapshot();
            assert_retained(&before, &after);
            assert!(
                after
                    .memory
                    .regions
                    .iter()
                    .any(|region| region.gpa == grant.start())
            );

            if cpus == 2 {
                assert!(matches!(
                    after.last_failure,
                    Some(AxVmError::InvalidState {
                        operation: "test CPU_ON cleanup",
                        ..
                    })
                ));
            } else {
                // The refused revocation is the only failure recorded for this
                // run; a clean guest reset adds none of its own.
                assert_eq!(
                    after.last_failure.as_ref().map(ToString::to_string),
                    Some(refused.to_string())
                );
            }
            assert_eq!(after.last_stop_reason, Some(crate::StopReason::GuestReset));
            assert_eq!(after.run, Some(run), "DMA guest was restarted");
            assert!(memory.read_bytes(MAILBOX.into(), &mut [0; 4]).is_err());
            assert!(vm.start().unwrap().wait().is_err());
            assert!(vm.destroy().unwrap().wait().is_err());
            std::mem::forget(manager);
        }
    }

    #[axtest::axtest]
    fn unknown_owner_blocks_release_but_management_retry_confirms_managed_owners() {
        let pending = ControlledStop::new(false);
        let completed = ControlledStop::new(true);
        *MANAGED_FIXTURE.lock().unwrap() = Some(ManagedFixture {
            owners: [pending.clone(), completed.clone()],
            unknown: true,
            mapping_base: 0x0a00_6000,
        });
        let manager = VmManager::new().unwrap();
        let vm = manager
            .create(create_plan(MIXED_VM, 1, None))
            .unwrap()
            .wait()
            .unwrap();
        *MANAGED_FIXTURE.lock().unwrap() = None;
        let run = vm.start().unwrap().wait().unwrap();
        let memory = vm.guest_memory(run).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut ready = [0; 4];
            memory.read_bytes(MAILBOX.into(), &mut ready).unwrap();
            if ready == 1u32.to_le_bytes() && vm.snapshot().cpu.running_vcpu_count == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "guest CPU did not start: {:?}",
                vm.snapshot()
            );
            crate::host::task::yield_now();
        }
        let grant = add_dynamic_grant(&vm, run);
        memory.write_bytes(grant.start(), &[0x5a]).unwrap();
        let before = vm.snapshot();

        // A running VM with an unknown assignment rejects management stop
        // without changing execution, memory or any managed owner.
        assert!(vm.stop(StopReason::Clean).unwrap().wait().is_err());
        let unchanged = vm.snapshot();
        assert_eq!(unchanged.state, VmStatus::Running);
        assert_eq!(unchanged.run, Some(run));
        assert_eq!(unchanged.cpu.running_vcpu_count, 1);
        assert_eq!(
            unchanged.memory.nested_page_table_root,
            before.memory.nested_page_table_root
        );
        let mut backing = [0];
        memory.read_bytes(grant.start(), &mut backing).unwrap();
        assert_eq!(backing, [0x5a]);
        assert_eq!(pending.stop_calls(), 0);
        assert_eq!(completed.stop_calls(), 0);

        // A nonreturning guest reset halts execution and retains backing for
        // both the unconfirmed managed owner and the unknown assignment.
        memory
            .write_bytes((MAILBOX + 8).into(), &1u32.to_le_bytes())
            .unwrap();
        while vm.snapshot().state != VmStatus::Stopped {
            assert!(
                Instant::now() < deadline,
                "guest reset stranded a partial VM: {:?}",
                vm.snapshot()
            );
            crate::host::task::yield_now();
        }
        let retained = vm.snapshot();
        assert_eq!(retained.run, Some(run));
        assert_eq!(
            retained.last_stop_reason,
            Some(crate::StopReason::GuestReset)
        );
        assert_retained(&before, &retained);
        assert_eq!(pending.stop_calls(), 1);
        assert_eq!(completed.stop_calls(), 1);
        assert!(completed.stopped.load(Ordering::Acquire));
        assert!(!pending.stopped.load(Ordering::Acquire));

        // Management teardown retries the unconfirmed managed owner even while
        // the unknown assignment keeps every release path closed.
        assert!(vm.stop(StopReason::Clean).unwrap().wait().is_err());
        let retrying = vm.snapshot();
        assert_eq!(retrying.state, VmStatus::Stopped);
        assert_eq!(retrying.run, Some(run));
        assert_retained(&before, &retrying);
        assert_eq!(pending.stop_calls(), 2);
        assert_eq!(
            completed.stop_calls(),
            1,
            "confirmed owner must not stop again"
        );

        // After the managed owner confirms, the unknown assignment alone keeps
        // backing, root and run alive; no later generation or destroy commits.
        pending.ready.store(true, Ordering::Release);
        assert!(vm.stop(StopReason::Clean).unwrap().wait().is_err());
        let blocked = vm.snapshot();
        assert_eq!(blocked.state, VmStatus::Stopped);
        assert_eq!(blocked.run, Some(run));
        assert_retained(&before, &blocked);
        assert!(pending.stopped.load(Ordering::Acquire));
        assert_eq!(pending.stop_calls(), 3);
        assert_eq!(completed.stop_calls(), 1);
        assert!(
            blocked
                .memory
                .regions
                .iter()
                .any(|region| region.gpa == grant.start()),
            "retained backing was released after managed owners confirmed"
        );
        assert!(memory.read_bytes(grant.start(), &mut backing).is_err());

        assert!(vm.start().unwrap().wait().is_err());
        assert!(vm.reset().unwrap().wait().is_err());
        assert!(vm.destroy().unwrap().wait().is_err());
        let final_state = vm.snapshot();
        assert_eq!(final_state.state, VmStatus::Stopped);
        assert_eq!(final_state.run, Some(run));
        assert_retained(&before, &final_state);
        assert_eq!(pending.stop_calls(), 3);
        assert_eq!(completed.stop_calls(), 1);
        std::mem::forget(manager);
    }
}
