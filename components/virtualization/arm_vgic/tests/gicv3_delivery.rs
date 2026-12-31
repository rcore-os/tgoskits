use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use arm_vgic::{
    CpuInterfaceSnapshot, GicAffinity, GicV3Backend, GicV3BackendError, GicV3Config,
    GicV3Controller, GicV3HardwareCapabilities, GicV3MmioRegion, GicV3SpiOwnership, GicV3VcpuWake,
    GicVcpuId, IntId, InterruptState, ListRegisterState, NativeStateDetail, PhysicalIrqId, PpiId,
    SgiId, SgiTarget, SpiId, TriggerMode, VgicError, VgicResult,
};
use axvm_types::AccessWidth;

mod support;

const GICD_CTLR: u64 = 0x0000;
const GICD_TYPER: u64 = 0x0004;
const GICD_ISENABLER: u64 = 0x0100;
const GICD_ICPENDR: u64 = 0x0280;
const GICD_IPRIORITYR: u64 = 0x0400;
const GICD_IROUTER: u64 = 0x6000;
const GIC_PIDR2: u64 = 0xffe8;
const GICR_CTLR: u64 = 0x0000;
const GICR_TYPER: u64 = 0x0008;
const GICR_PROPBASER: u64 = 0x0070;
const GICR_PENDBASER: u64 = 0x0078;
const GICR_SGI_BASE: u64 = 0x1_0000;
const ICH_HCR_UIE: u64 = 1 << 1;
const ICH_HCR_LRENPIE: u64 = 1 << 2;
const ICH_HCR_NPIE: u64 = 1 << 3;
const ICH_HCR_TDIR: u64 = 1 << 14;

#[test]
fn physical_distributor_capabilities_are_not_fabricated_for_the_guest() {
    let capabilities = GicV3HardwareCapabilities::from_distributor_typer(0x0f).unwrap();
    let config = GicV3Config::new(
        GicV3SpiOwnership::Explicit,
        GicV3MmioRegion::new(0x0800_0000, 0x1_0000).unwrap(),
        GicV3MmioRegion::new(0x080a_0000, 0x2_0000).unwrap(),
        0x2_0000,
        1,
    )
    .unwrap()
    .with_hardware_capabilities(capabilities)
    .unwrap();
    let controller = GicV3Controller::new(config, Arc::new(TestBackend::default())).unwrap();

    let typer = controller
        .read_distributor(GICD_TYPER, AccessWidth::Dword)
        .unwrap();
    assert_eq!(typer & (1 << 24), 0, "A3V must follow the physical GIC");
    assert_eq!(typer & (1 << 26), 0, "RSS must follow the physical GIC");
    assert_eq!((typer & 0x1f) + 1, 16, "RK3568 exposes 480 SPIs");
}

#[test]
fn checked_mmio_rejects_bad_accesses_and_preserves_raz_wi() {
    let (controller, _) = controller(2, 2);
    let _vcpu0 = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let _vcpu1 = attach(&controller, 1, GicAffinity::new(0, 0, 1, 2));

    assert!(matches!(
        controller.read_distributor(GICD_CTLR, AccessWidth::Qword),
        Err(VgicError::InvalidAccess { .. })
    ));
    assert!(matches!(
        controller.read_distributor(0x1_0000, AccessWidth::Dword),
        Err(VgicError::InvalidAccess { .. })
    ));
    assert_eq!(
        controller
            .read_distributor(0x1000, AccessWidth::Dword)
            .unwrap(),
        0
    );
    let distributor_control = controller
        .read_distributor(GICD_CTLR, AccessWidth::Dword)
        .unwrap();
    assert_ne!(distributor_control & (1 << 4), 0);
    assert_eq!(distributor_control & (1 << 5), 0);
    let distributor_type = controller
        .read_distributor(GICD_TYPER, AccessWidth::Dword)
        .unwrap();
    assert_eq!(((distributor_type >> 19) & 0x1f) + 1, 16);
    assert_ne!(distributor_type & (1 << 24), 0);
    assert_eq!(
        controller
            .read_distributor(GIC_PIDR2, AccessWidth::Dword)
            .unwrap(),
        0x3b
    );

    let first_typer = controller
        .read_redistributor(GicVcpuId::new(0), 0x8, AccessWidth::Qword)
        .unwrap();
    let last_typer = controller
        .read_redistributor(GicVcpuId::new(1), 0x8, AccessWidth::Qword)
        .unwrap();
    assert_eq!(first_typer & (1 << 4), 0);
    assert_ne!(last_typer & (1 << 4), 0);
    assert_eq!(last_typer >> 32, 0x0000_0102);
    assert_eq!(
        controller
            .read_redistributor(GicVcpuId::new(0), GIC_PIDR2, AccessWidth::Dword)
            .unwrap(),
        0x3b
    );
}

#[test]
fn redistributor_lpi_registers_are_raz_wi_without_an_its() {
    let (controller, _) = controller(1, 2);
    let vcpu = GicVcpuId::new(0);
    let _binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));

    controller
        .write_redistributor(vcpu, GICR_CTLR, AccessWidth::Dword, 1)
        .unwrap();
    controller
        .write_redistributor(vcpu, GICR_PROPBASER, AccessWidth::Qword, 0x1234_5000)
        .unwrap();
    controller
        .write_redistributor(vcpu, GICR_PENDBASER, AccessWidth::Qword, 0x5678_9000)
        .unwrap();

    assert_eq!(
        controller
            .read_redistributor(vcpu, GICR_CTLR, AccessWidth::Dword)
            .unwrap(),
        0
    );
    assert_eq!(
        controller
            .read_redistributor(vcpu, GICR_PROPBASER, AccessWidth::Qword)
            .unwrap(),
        0
    );
    assert_eq!(
        controller
            .read_redistributor(vcpu, GICR_PENDBASER, AccessWidth::Qword)
            .unwrap(),
        0
    );
    assert_eq!(
        controller
            .read_redistributor(vcpu, GICR_TYPER, AccessWidth::Qword)
            .unwrap()
            & 1,
        0
    );
}

#[test]
fn spi_route_delivers_to_the_selected_redistributor() {
    let (controller, backend) = controller(2, 2);
    let vcpu0 = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let vcpu1 = attach(&controller, 1, GicAffinity::new(0, 0, 0, 1));
    let spi = SpiId::new(32).unwrap();

    enable_spi(&controller, spi);
    controller
        .write_distributor(
            GICD_IROUTER + u64::from(spi.raw()) * 8,
            AccessWidth::Qword,
            1,
        )
        .unwrap();
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();
    controller.pulse_spi(spi).unwrap();
    vcpu0.load().unwrap();
    vcpu1.load().unwrap();

    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(backend.loaded_intids(1), vec![IntId::Spi(spi)]);
}

#[test]
fn rerouting_a_pending_spi_removes_the_old_redistributor_delivery() {
    let (controller, backend) = controller(2, 2);
    let vcpu0 = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let vcpu1 = attach(&controller, 1, GicAffinity::new(0, 0, 0, 1));
    let spi = SpiId::new(32).unwrap();

    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();
    controller.pulse_spi(spi).unwrap();
    controller
        .write_distributor(
            GICD_IROUTER + u64::from(spi.raw()) * 8,
            AccessWidth::Qword,
            1,
        )
        .unwrap();
    vcpu0.load().unwrap();
    vcpu1.load().unwrap();

    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(backend.loaded_intids(1), vec![IntId::Spi(spi)]);
}

#[test]
fn rerouting_a_loaded_level_spi_does_not_requeue_it_on_the_old_vcpu() {
    // A route change is significant even when the LR is still Pending.
    for completed in [false, true] {
        let (controller, backend) = controller(2, 1);
        let vcpu0 = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
        let vcpu1 = attach(&controller, 1, GicAffinity::new(0, 0, 0, 1));
        let spi = SpiId::new(32).unwrap();

        enable_spi(&controller, spi);
        controller
            .configure_spi_input(spi, TriggerMode::Level)
            .unwrap();
        controller.set_spi_level(spi, true).unwrap();
        vcpu0.load().unwrap();
        controller
            .write_distributor(
                GICD_IROUTER + u64::from(spi.raw()) * 8,
                AccessWidth::Qword,
                1,
            )
            .unwrap();
        if completed {
            backend.complete_all(0);
        }
        vcpu0.save().unwrap();

        vcpu0.load().unwrap();
        vcpu1.load().unwrap();
        assert!(
            backend.loaded_intids(0).is_empty(),
            "a route change must not restore the old vCPU delivery"
        );
        assert_eq!(backend.loaded_intids(1), vec![IntId::Spi(spi)]);
    }
}

#[test]
fn deactivating_a_level_spi_with_no_routed_vcpu_preserves_pending_delivery() {
    let (controller, backend) = controller(2, 1);
    let vcpu0 = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let vcpu1 = attach(&controller, 1, GicAffinity::new(0, 0, 0, 1));
    let spi = SpiId::new(32).unwrap();

    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Level)
        .unwrap();
    controller.set_spi_level(spi, true).unwrap();
    vcpu0.load().unwrap();
    backend.activate_all(0);
    vcpu0.save().unwrap();

    controller
        .write_distributor(
            GICD_IROUTER + u64::from(spi.raw()) * 8,
            AccessWidth::Qword,
            2,
        )
        .unwrap();
    vcpu0.deactivate_saved(IntId::Spi(spi)).unwrap();
    assert_eq!(
        controller.interrupt_state(None, IntId::Spi(spi)).unwrap(),
        InterruptState::Pending
    );

    controller
        .write_distributor(
            GICD_IROUTER + u64::from(spi.raw()) * 8,
            AccessWidth::Qword,
            1,
        )
        .unwrap();
    vcpu0.load().unwrap();
    vcpu1.load().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(backend.loaded_intids(1), vec![IntId::Spi(spi)]);
}

#[test]
fn attaching_the_routed_vcpu_delivers_a_parked_level_spi() {
    let (controller, backend) = controller(2, 1);
    let vcpu0 = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();

    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Level)
        .unwrap();
    controller.set_spi_level(spi, true).unwrap();
    vcpu0.load().unwrap();
    backend.activate_all(0);
    vcpu0.save().unwrap();

    controller
        .write_distributor(
            GICD_IROUTER + u64::from(spi.raw()) * 8,
            AccessWidth::Qword,
            1,
        )
        .unwrap();
    vcpu0.deactivate_saved(IntId::Spi(spi)).unwrap();

    let vcpu1 = attach(&controller, 1, GicAffinity::new(0, 0, 0, 1));
    vcpu1.load().unwrap();
    assert_eq!(backend.loaded_intids(1), vec![IntId::Spi(spi)]);
}

#[test]
fn spi_refill_preserves_the_distributor_priority() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();

    controller
        .write_distributor(
            GICD_IPRIORITYR + u64::from(spi.raw()),
            AccessWidth::Byte,
            0x20,
        )
        .unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();
    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();

    assert_eq!(backend.loaded_priorities(0), vec![0x20]);
}

#[test]
fn software_pending_refill_selects_the_highest_priority_interrupt() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let low_priority = SpiId::new(32).unwrap();
    let high_priority = SpiId::new(33).unwrap();

    for (spi, priority) in [(low_priority, 0xa0), (high_priority, 0x20)] {
        controller
            .write_distributor(
                GICD_IPRIORITYR + u64::from(spi.raw()),
                AccessWidth::Byte,
                priority,
            )
            .unwrap();
        enable_spi(&controller, spi);
        controller
            .configure_spi_input(spi, TriggerMode::Edge)
            .unwrap();
    }
    controller.pulse_spi(low_priority).unwrap();
    controller.pulse_spi(high_priority).unwrap();

    binding.load().unwrap();
    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(high_priority)]);
}

#[test]
fn failed_backend_load_spills_lrs_and_preserves_interrupt_for_retry() {
    let (controller, backend) = controller(1, 1);
    let vcpu = GicVcpuId::new(0);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();

    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();
    controller.pulse_spi(spi).unwrap();
    backend.fail_next_load();

    assert!(matches!(binding.load(), Err(VgicError::Backend { .. })));
    assert_eq!(controller.software_pending_count(vcpu).unwrap(), 1);
    assert!(
        binding
            .cpu_interface_snapshot()
            .unwrap()
            .list_registers()
            .iter()
            .all(Option::is_none)
    );

    assert!(backend.loaded_intids(0).is_empty());
    binding.load().unwrap();
    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(spi)]);

    binding.save().unwrap();
    backend.fail_next_load();
    backend.fail_next_reset.store(true, Ordering::Release);
    assert!(matches!(binding.load(), Err(VgicError::Backend { .. })));
    assert!(binding.check_retired().is_err());
    assert!(binding.load().is_err());
}

#[test]
fn invalid_late_backing_does_not_publish_earlier_completions() {
    let (controller, backend) = controller(1, 2);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    for id in [32, 33] {
        let spi = SpiId::new(id).unwrap();
        enable_spi(&controller, spi);
        controller
            .configure_spi_input(spi, TriggerMode::Edge)
            .unwrap();
        controller.pulse_spi(spi).unwrap();
    }
    binding.load().unwrap();
    let before = binding.cpu_interface_snapshot().unwrap();
    {
        let mut bank = backend.interfaces.lock().unwrap();
        let observed = bank.get_mut(&binding.vcpu()).unwrap();
        observed.set_vmcr(0);
        let slots = observed.list_registers_mut();
        slots[0] = None;
        let old = slots[1].unwrap();
        slots[1] = Some(ListRegisterState::new_physical(
            old.intid(),
            old.priority(),
            old.state(),
            PhysicalIrqId::new(100),
        ));
    }
    assert!(matches!(
        binding.save(),
        Err(VgicError::NativeState {
            detail: NativeStateDetail::BackingMismatch { .. },
            ..
        })
    ));
    assert!(backend.retired_interrupts().is_empty());
    assert_eq!(binding.cpu_interface_snapshot().unwrap(), before);
    assert!(binding.check_retired().is_err());
    assert!(binding.load().is_err());
}

#[test]
fn failed_save_resets_the_bank_without_publishing_partial_observations() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    binding.load().unwrap();
    let before = binding.cpu_interface_snapshot().unwrap();
    backend.fail_save.store(true, Ordering::Release);
    assert!(matches!(binding.save(), Err(VgicError::Backend { .. })));
    assert!(backend.interfaces.lock().unwrap().is_empty());
    assert_eq!(binding.cpu_interface_snapshot().unwrap(), before);
    binding.check_unloaded().unwrap();
    assert!(binding.check_retired().is_err());
    assert!(binding.load().is_err());
}

#[test]
fn failed_retirement_prevents_reentry_after_harvesting_the_bank() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();
    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();
    backend.complete_all(0);
    backend.fail_retire.store(true, Ordering::Release);
    assert!(matches!(binding.save(), Err(VgicError::Backend { .. })));
    binding.check_unloaded().unwrap();
    assert!(binding.check_retired().is_err());
    assert!(binding.load().is_err());
    assert!(backend.retired_interrupts().is_empty());
}

#[test]
fn sgi_affinity_and_ppi_delivery_are_vcpu_private() {
    let (controller, backend) = controller(2, 2);
    let affinity0 = GicAffinity::new(0, 0, 0, 0);
    let affinity1 = GicAffinity::new(0, 0, 0, 1);
    let vcpu0 = attach(&controller, 0, affinity0);
    let vcpu1 = attach(&controller, 1, affinity1);

    let ppi = PpiId::new(30).unwrap();
    controller
        .write_redistributor(
            GicVcpuId::new(1),
            GICR_SGI_BASE + GICD_ISENABLER,
            AccessWidth::Dword,
            1 << ppi.raw(),
        )
        .unwrap();
    controller
        .set_ppi_level(GicVcpuId::new(1), ppi, true)
        .unwrap();
    controller
        .send_sgi(
            GicVcpuId::new(0),
            SgiId::new(3).unwrap(),
            SgiTarget::Affinities(vec![affinity1]),
        )
        .unwrap();
    vcpu0.load().unwrap();
    vcpu1.load().unwrap();

    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(
        backend.loaded_intids(1),
        vec![IntId::Ppi(ppi), IntId::Sgi(SgiId::new(3).unwrap())]
    );
}

#[test]
fn pending_query_observes_private_interrupts_before_and_after_lr_refill() {
    let (controller, _) = controller(1, 2);
    let vcpu = GicVcpuId::new(0);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let timer = PpiId::new(27).unwrap();

    assert!(!binding.has_pending_interrupt().unwrap());
    controller
        .write_redistributor(
            vcpu,
            GICR_SGI_BASE + GICD_ISENABLER,
            AccessWidth::Dword,
            1 << timer.raw(),
        )
        .unwrap();
    controller.set_ppi_level(vcpu, timer, true).unwrap();
    assert!(binding.has_pending_interrupt().unwrap());

    binding.load().unwrap();
    assert!(
        binding.has_pending_interrupt().unwrap(),
        "WFI predicates must observe pending interrupts already resident in an LR"
    );
}

#[test]
fn deasserting_a_pending_ppi_withdraws_the_saved_lr_before_wfi_wait() {
    let (controller, backend) = controller(1, 2);
    let vcpu = GicVcpuId::new(0);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let timer = PpiId::new(27).unwrap();

    controller
        .write_redistributor(
            vcpu,
            GICR_SGI_BASE + GICD_ISENABLER,
            AccessWidth::Dword,
            1 << timer.raw(),
        )
        .unwrap();
    binding.load_with_ppi_levels(&[(timer, true)]).unwrap();
    assert!(binding.has_pending_interrupt().unwrap());

    // The timer can be lowered while exit handling still owns the live CPU
    // interface. Saving it must fold the withdrawal into the WFI predicate.
    let observation = binding.save_with_ppi_levels([(timer, false)]).unwrap();

    assert_eq!(observation, [InterruptState::Inactive]);
    assert!(
        !binding.has_pending_interrupt().unwrap(),
        "a lowered timer line must not keep WFI runnable through a stale pending LR"
    );
    binding.load().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
    binding.save().unwrap();

    controller.set_ppi_level(vcpu, timer, true).unwrap();
    assert!(
        binding.has_pending_interrupt().unwrap(),
        "a later level assertion must still create a fresh delivery"
    );
}

#[test]
fn clearing_a_loaded_sgi_pending_waits_for_hardware_save() {
    let (controller, backend) = controller(1, 1);
    let vcpu = GicVcpuId::new(0);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let sgi = SgiId::new(3).unwrap();

    controller.send_sgi(vcpu, sgi, SgiTarget::SelfOnly).unwrap();
    binding.load().unwrap();
    controller
        .write_redistributor(
            vcpu,
            GICR_SGI_BASE + GICD_ICPENDR,
            AccessWidth::Dword,
            1 << sgi.raw(),
        )
        .unwrap();
    binding.save().unwrap();
    binding.load().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
    binding.save().unwrap();
}

#[test]
fn deasserting_a_pending_spi_withdraws_the_saved_lr_before_wfi_wait() {
    let (controller, backend) = controller(1, 2);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let line = SpiId::new(32).unwrap();

    enable_spi(&controller, line);
    controller
        .configure_spi_input(line, TriggerMode::Level)
        .unwrap();
    controller.set_spi_level(line, true).unwrap();
    binding.load().unwrap();
    binding.save().unwrap();
    assert!(binding.has_pending_interrupt().unwrap());

    controller.set_spi_level(line, false).unwrap();

    assert!(
        !binding.has_pending_interrupt().unwrap(),
        "a lowered device line must not keep WFI runnable through a stale pending LR"
    );
    assert_eq!(
        controller.interrupt_state(None, IntId::Spi(line)).unwrap(),
        InterruptState::Inactive
    );
    binding.load().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
    binding.save().unwrap();

    controller.set_spi_level(line, true).unwrap();
    assert!(
        binding.has_pending_interrupt().unwrap(),
        "a later level assertion must still create a fresh delivery"
    );
}

#[test]
fn deasserting_a_loaded_spi_reconciles_hardware_before_the_next_entry() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Level)
        .unwrap();

    controller.set_spi_level(spi, true).unwrap();
    binding.load().unwrap();
    controller.set_spi_level(spi, false).unwrap();
    binding.save().unwrap();
    binding.load().unwrap();
    assert!(
        backend.loaded_intids(0).is_empty(),
        "a lowered loaded SPI must not be replayed on the next entry"
    );
    binding.save().unwrap();

    controller.set_spi_level(spi, true).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);
    controller.set_spi_level(spi, false).unwrap();
    binding.save().unwrap();
    binding.load().unwrap();
    assert_eq!(
        backend.loaded_states(0),
        vec![InterruptState::Active],
        "an accepted SPI must retain its active identity for guest deactivation"
    );
    backend.complete_all(0);
    binding.save().unwrap();

    controller.set_spi_level(spi, true).unwrap();
    binding.load().unwrap();
    let controller_during_save = controller.clone();
    backend.set_save_hook(move || controller_during_save.set_spi_level(spi, false).unwrap());
    binding.save().unwrap();
    binding.load().unwrap();
    assert!(
        backend.loaded_intids(0).is_empty(),
        "withdrawal after the save snapshot must still be reconciled"
    );
    binding.save().unwrap();
}

#[test]
fn lr_exhaustion_queues_and_refills_without_repeating_completed_edges() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let first = SpiId::new(32).unwrap();
    let second = SpiId::new(33).unwrap();
    enable_spi(&controller, first);
    enable_spi(&controller, second);
    controller
        .configure_spi_input(first, TriggerMode::Edge)
        .unwrap();
    controller
        .configure_spi_input(second, TriggerMode::Edge)
        .unwrap();

    controller.pulse_spi(first).unwrap();
    controller.pulse_spi(second).unwrap();
    binding.load().unwrap();
    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(first)]);
    assert_eq!(
        controller
            .software_pending_count(GicVcpuId::new(0))
            .unwrap(),
        1
    );
    assert_ne!(backend.loaded_hcr(0) & ICH_HCR_UIE, 0);
    assert_ne!(backend.loaded_hcr(0) & ICH_HCR_NPIE, 0);

    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(second)]);
    assert_eq!(
        controller
            .software_pending_count(GicVcpuId::new(0))
            .unwrap(),
        0
    );
    assert_eq!(backend.loaded_hcr(0) & ICH_HCR_UIE, 0);

    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(
        controller
            .interrupt_state(None, IntId::Spi(second))
            .unwrap(),
        InterruptState::Inactive
    );
}

#[test]
fn active_lr_spills_for_a_higher_priority_pending_interrupt() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let low_priority = SpiId::new(32).unwrap();
    let high_priority = SpiId::new(33).unwrap();

    for (spi, priority) in [(low_priority, 0xa0), (high_priority, 0x20)] {
        controller
            .write_distributor(
                GICD_IPRIORITYR + u64::from(spi.raw()),
                AccessWidth::Byte,
                priority,
            )
            .unwrap();
        enable_spi(&controller, spi);
        controller
            .configure_spi_input(spi, TriggerMode::Edge)
            .unwrap();
    }

    controller.pulse_spi(low_priority).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);
    binding.save().unwrap();

    controller.pulse_spi(high_priority).unwrap();
    binding.load().unwrap();

    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(high_priority)]);
    let hcr = backend.loaded_hcr(0);
    assert_ne!(hcr & ICH_HCR_UIE, 0);
    assert_ne!(hcr & ICH_HCR_LRENPIE, 0);
    assert_eq!(hcr & ICH_HCR_NPIE, 0);
    assert_ne!(hcr & ICH_HCR_TDIR, 0);
}

#[test]
fn pending_non_active_interrupt_preempts_an_active_pending_lr() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let repeating = SpiId::new(32).unwrap();
    let fresh = SpiId::new(33).unwrap();

    for spi in [repeating, fresh] {
        enable_spi(&controller, spi);
        controller
            .configure_spi_input(spi, TriggerMode::Edge)
            .unwrap();
    }
    controller.pulse_spi(repeating).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);
    binding.save().unwrap();

    controller.pulse_spi(repeating).unwrap();
    controller.pulse_spi(fresh).unwrap();
    binding.load().unwrap();

    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(fresh)]);
}

#[test]
fn trapped_dir_harvests_a_hardware_activation_before_deactivation() {
    let (controller, backend) = controller(1, 1);
    let vcpu = GicVcpuId::new(0);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let timer = PpiId::new(30).unwrap();

    controller
        .write_redistributor(
            vcpu,
            GICR_SGI_BASE + GICD_ISENABLER,
            AccessWidth::Dword,
            1 << timer.raw(),
        )
        .unwrap();
    controller.set_ppi_level(vcpu, timer, true).unwrap();
    binding.load().unwrap();

    // Hardware can activate the LR while the VM-local snapshot still says
    // Pending. A level timer is normally lowered before the guest writes DIR.
    backend.activate_all(0);
    controller.set_ppi_level(vcpu, timer, false).unwrap();
    binding.deactivate(IntId::Ppi(timer)).unwrap();

    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(
        controller
            .interrupt_state(Some(vcpu), IntId::Ppi(timer))
            .unwrap(),
        InterruptState::Inactive
    );
    assert_eq!(
        backend.retired_interrupts(),
        vec![(vcpu, IntId::Ppi(timer))]
    );
}

#[test]
fn loaded_level_deassertion_preserves_guest_eoi_retirement() {
    let (controller, backend) = controller(1, 1);
    let vcpu = GicVcpuId::new(0);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let timer = PpiId::new(27).unwrap();

    controller
        .write_redistributor(
            vcpu,
            GICR_SGI_BASE + GICD_ISENABLER,
            AccessWidth::Dword,
            1 << timer.raw(),
        )
        .unwrap();
    controller.set_ppi_level(vcpu, timer, true).unwrap();
    binding.load().unwrap();

    backend.complete_all(0);
    controller.set_ppi_level(vcpu, timer, false).unwrap();
    binding.save().unwrap();

    assert_eq!(
        backend.retired_interrupts(),
        vec![(vcpu, IntId::Ppi(timer))],
        "lowering a loaded timer line must not erase the LR identity before guest EOI is harvested"
    );
    assert_eq!(
        controller
            .interrupt_state(Some(vcpu), IntId::Ppi(timer))
            .unwrap(),
        InterruptState::Inactive
    );
}

#[test]
fn eoi_count_deactivates_an_active_interrupt_outside_the_lrs() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let low_priority = SpiId::new(32).unwrap();
    let high_priority = SpiId::new(33).unwrap();

    for (spi, priority) in [(low_priority, 0xa0), (high_priority, 0x20)] {
        controller
            .write_distributor(
                GICD_IPRIORITYR + u64::from(spi.raw()),
                AccessWidth::Byte,
                priority,
            )
            .unwrap();
        enable_spi(&controller, spi);
        controller
            .configure_spi_input(spi, TriggerMode::Edge)
            .unwrap();
    }

    controller.pulse_spi(low_priority).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);
    binding.save().unwrap();
    controller.pulse_spi(high_priority).unwrap();
    binding.load().unwrap();

    backend.set_eoi_count(0, 1);
    binding.synchronize().unwrap();

    assert_eq!(
        controller
            .interrupt_state(None, IntId::Spi(low_priority))
            .unwrap(),
        InterruptState::Inactive
    );
    assert_eq!(
        backend.retired_interrupts(),
        vec![(GicVcpuId::new(0), IntId::Spi(low_priority))]
    );
}

#[test]
fn lr_lifecycle_preserves_pending_active_and_inactive_states() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();

    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();
    assert_eq!(
        controller.interrupt_state(None, IntId::Spi(spi)).unwrap(),
        InterruptState::Pending
    );

    backend.activate_all(0);
    binding.save().unwrap();
    assert_eq!(
        controller.interrupt_state(None, IntId::Spi(spi)).unwrap(),
        InterruptState::Active
    );

    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert_eq!(
        controller.interrupt_state(None, IntId::Spi(spi)).unwrap(),
        InterruptState::Inactive
    );
}

#[test]
fn pause_resume_preserves_saved_cpu_interface_context() {
    const GUEST_HCR_STATE: u64 = 1 << 20;
    const GUEST_VMCR_STATE: u64 = 0x5a00_0202;
    const GUEST_APR_STATE: [u64; 4] = [0x1, 0x20, 0x400, 0x8000];

    let (controller, backend) = controller(1, 2);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();
    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();

    backend.simulate_guest_context(0, GUEST_HCR_STATE, GUEST_VMCR_STATE, GUEST_APR_STATE);
    binding.save().unwrap();

    let paused = binding.cpu_interface_snapshot().unwrap();
    assert_ne!(paused.hcr() & GUEST_HCR_STATE, 0);
    assert_eq!(paused.vmcr(), GUEST_VMCR_STATE);
    assert_eq!(paused.apr(), &GUEST_APR_STATE);
    assert_eq!(
        paused
            .list_registers()
            .iter()
            .flatten()
            .map(|entry| (entry.intid(), entry.state()))
            .collect::<Vec<_>>(),
        vec![(IntId::Spi(spi), InterruptState::Active)]
    );

    binding.load().unwrap();
    let resumed = backend.loaded_state(0);
    assert_ne!(resumed.hcr() & GUEST_HCR_STATE, 0);
    assert_eq!(resumed.vmcr(), GUEST_VMCR_STATE);
    assert_eq!(resumed.apr(), &GUEST_APR_STATE);
    assert_eq!(
        resumed
            .list_registers()
            .iter()
            .flatten()
            .map(|entry| (entry.intid(), entry.state()))
            .collect::<Vec<_>>(),
        vec![(IntId::Spi(spi), InterruptState::Active)]
    );
    binding.save().unwrap();
}

#[test]
fn retiring_lr_notifies_the_backend_once() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();

    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();
    backend.complete_all(0);
    binding.synchronize().unwrap();
    binding.synchronize().unwrap();

    assert_eq!(
        backend.retired_interrupts(),
        vec![(GicVcpuId::new(0), IntId::Spi(spi))]
    );
}

#[test]
fn active_lr_merges_redelivery_into_the_hardware_state() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();

    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);
    binding.save().unwrap();

    controller.pulse_spi(spi).unwrap();
    binding.synchronize().unwrap();

    assert_eq!(
        backend.loaded_states(0),
        vec![InterruptState::ActivePending]
    );

    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
    assert_eq!(
        controller.interrupt_state(None, IntId::Spi(spi)).unwrap(),
        InterruptState::Inactive
    );
}

#[test]
fn inflight_edge_preserves_redelivery_when_hardware_activation_is_not_yet_saved() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Edge)
        .unwrap();

    controller.pulse_spi(spi).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);

    controller.pulse_spi(spi).unwrap();
    binding.synchronize().unwrap();

    assert_eq!(
        backend.loaded_states(0),
        vec![InterruptState::ActivePending]
    );
}

#[test]
fn active_level_retriggers_only_after_the_current_delivery_completes() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Level)
        .unwrap();

    controller.set_spi_level(spi, true).unwrap();
    binding.load().unwrap();
    backend.activate_all(0);
    binding.synchronize().unwrap();

    assert_eq!(backend.loaded_states(0), vec![InterruptState::Active]);

    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert_eq!(backend.loaded_states(0), vec![InterruptState::Pending]);
}

#[test]
fn asserted_level_retriggers_after_completion_until_deasserted() {
    let (controller, backend) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));
    let spi = SpiId::new(32).unwrap();
    enable_spi(&controller, spi);
    controller
        .configure_spi_input(spi, TriggerMode::Level)
        .unwrap();

    controller.set_spi_level(spi, true).unwrap();
    binding.load().unwrap();
    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert_eq!(backend.loaded_intids(0), vec![IntId::Spi(spi)]);

    controller.set_spi_level(spi, false).unwrap();
    backend.complete_all(0);
    binding.synchronize().unwrap();
    assert!(backend.loaded_intids(0).is_empty());
}

#[test]
fn dropping_vcpu_binding_releases_redistributor_for_retry() {
    let (controller, _) = controller(1, 1);
    let binding = attach(&controller, 0, GicAffinity::new(0, 0, 0, 0));

    drop(binding);

    let rebound = controller.attach_vcpu(
        GicVcpuId::new(0),
        GicAffinity::new(0, 0, 0, 0),
        Arc::new(NoopWake),
    );
    assert!(rebound.is_ok());
}

fn controller(
    vcpu_count: usize,
    list_register_count: usize,
) -> (GicV3Controller, Arc<TestBackend>) {
    let config = GicV3Config::new(
        GicV3SpiOwnership::AllGuestOwned,
        GicV3MmioRegion::new(0x0800_0000, 0x1_0000).unwrap(),
        GicV3MmioRegion::new(0x080a_0000, 0x2_0000 * vcpu_count as u64).unwrap(),
        0x2_0000,
        vcpu_count,
    )
    .unwrap()
    .with_spi_count(32)
    .unwrap()
    .with_list_register_count(list_register_count)
    .unwrap();
    let backend = Arc::new(TestBackend::default());
    let controller = GicV3Controller::new(config, backend.clone()).unwrap();
    (controller, backend)
}

fn attach(
    controller: &GicV3Controller,
    raw_vcpu: usize,
    affinity: GicAffinity,
) -> arm_vgic::VcpuInterruptBinding {
    controller
        .attach_vcpu(GicVcpuId::new(raw_vcpu), affinity, Arc::new(NoopWake))
        .unwrap()
}

fn enable_spi(controller: &GicV3Controller, spi: SpiId) {
    let bank = u64::from(spi.raw() / 32);
    let bit = spi.raw() % 32;
    controller
        .write_distributor(GICD_ISENABLER + bank * 4, AccessWidth::Dword, 1 << bit)
        .unwrap();
    controller
        .write_distributor(GICD_CTLR, AccessWidth::Dword, 1 << 1)
        .unwrap();
}

struct NoopWake;

impl GicV3VcpuWake for NoopWake {
    fn wake(&self) -> VgicResult {
        Ok(())
    }
}

#[derive(Default)]
struct TestBackend {
    interfaces: Mutex<BTreeMap<GicVcpuId, CpuInterfaceSnapshot>>,
    retired: Mutex<Vec<(GicVcpuId, IntId)>>,
    fail_next_load: AtomicBool,
    fail_next_reset: AtomicBool,
    fail_save: AtomicBool,
    fail_retire: AtomicBool,
    save_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl TestBackend {
    fn fail_next_load(&self) {
        self.fail_next_load.store(true, Ordering::Release);
    }

    fn set_save_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.save_hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn loaded_hcr(&self, raw_vcpu: usize) -> u64 {
        self.interfaces
            .lock()
            .unwrap()
            .get(&GicVcpuId::new(raw_vcpu))
            .map_or(0, CpuInterfaceSnapshot::hcr)
    }

    fn loaded_state(&self, raw_vcpu: usize) -> CpuInterfaceSnapshot {
        self.interfaces
            .lock()
            .unwrap()
            .get(&GicVcpuId::new(raw_vcpu))
            .cloned()
            .expect("the test vCPU must have a loaded CPU-interface state")
    }

    fn loaded_intids(&self, raw_vcpu: usize) -> Vec<IntId> {
        self.interfaces
            .lock()
            .unwrap()
            .get(&GicVcpuId::new(raw_vcpu))
            .into_iter()
            .flat_map(CpuInterfaceSnapshot::list_registers)
            .flatten()
            .map(|entry| entry.intid())
            .collect()
    }

    fn loaded_priorities(&self, raw_vcpu: usize) -> Vec<u8> {
        self.interfaces
            .lock()
            .unwrap()
            .get(&GicVcpuId::new(raw_vcpu))
            .into_iter()
            .flat_map(CpuInterfaceSnapshot::list_registers)
            .flatten()
            .map(|entry| entry.priority().raw())
            .collect()
    }

    fn loaded_states(&self, raw_vcpu: usize) -> Vec<InterruptState> {
        self.interfaces
            .lock()
            .unwrap()
            .get(&GicVcpuId::new(raw_vcpu))
            .into_iter()
            .flat_map(CpuInterfaceSnapshot::list_registers)
            .flatten()
            .map(|entry| entry.state())
            .collect()
    }

    fn complete_all(&self, raw_vcpu: usize) {
        if let Some(state) = self
            .interfaces
            .lock()
            .unwrap()
            .get_mut(&GicVcpuId::new(raw_vcpu))
        {
            state.list_registers_mut().fill(None);
        }
    }

    fn activate_all(&self, raw_vcpu: usize) {
        if let Some(state) = self
            .interfaces
            .lock()
            .unwrap()
            .get_mut(&GicVcpuId::new(raw_vcpu))
        {
            for entry in state.list_registers_mut().iter_mut().flatten() {
                entry.set_state(InterruptState::Active);
            }
        }
    }

    fn set_eoi_count(&self, raw_vcpu: usize, count: u8) {
        const ICH_HCR_EOI_COUNT_MASK: u64 = 0x1f << 27;

        if let Some(state) = self
            .interfaces
            .lock()
            .unwrap()
            .get_mut(&GicVcpuId::new(raw_vcpu))
        {
            state
                .set_hcr((state.hcr() & !ICH_HCR_EOI_COUNT_MASK) | (u64::from(count & 0x1f) << 27));
        }
    }

    fn simulate_guest_context(&self, raw_vcpu: usize, hcr: u64, vmcr: u64, apr: [u64; 4]) {
        let mut interfaces = self.interfaces.lock().unwrap();
        let state = interfaces
            .get_mut(&GicVcpuId::new(raw_vcpu))
            .expect("the test vCPU must have a loaded CPU-interface state");
        state.set_hcr(state.hcr() | hcr);
        state.set_vmcr(vmcr);
        for (index, value) in apr.into_iter().enumerate() {
            assert!(state.set_apr(index, value));
        }
        for entry in state.list_registers_mut().iter_mut().flatten() {
            entry.set_state(InterruptState::Active);
        }
    }

    fn retired_interrupts(&self) -> Vec<(GicVcpuId, IntId)> {
        self.retired.lock().unwrap().clone()
    }
}

impl GicV3Backend for TestBackend {
    fn load_cpu_interface_snapshot(
        &self,
        vcpu: GicVcpuId,
        state: &CpuInterfaceSnapshot,
    ) -> Result<(), GicV3BackendError> {
        self.interfaces.lock().unwrap().insert(vcpu, state.clone());
        if self.fail_next_load.swap(false, Ordering::AcqRel) {
            return Err(GicV3BackendError::new(
                "load CPU interface",
                "injected restore failure",
            ));
        }
        Ok(())
    }

    fn reset_cpu_interface(&self, vcpu: GicVcpuId) -> Result<(), GicV3BackendError> {
        if self.fail_next_reset.swap(false, Ordering::AcqRel) {
            return Err(GicV3BackendError::new(
                "reset CPU interface",
                "injected reset failure",
            ));
        }
        self.interfaces.lock().unwrap().remove(&vcpu);
        Ok(())
    }

    fn save_cpu_interface_snapshot(
        &self,
        vcpu: GicVcpuId,
        state: &mut CpuInterfaceSnapshot,
    ) -> Result<(), GicV3BackendError> {
        if self.fail_save.swap(false, Ordering::AcqRel) {
            state.set_vmcr(0);
            return Err(GicV3BackendError::new(
                "save CPU interface",
                "injected save failure",
            ));
        }
        if let Some(hook) = self.save_hook.lock().unwrap().take() {
            hook();
        }
        if let Some(current) = self.interfaces.lock().unwrap().get(&vcpu) {
            state.set_hcr(current.hcr());
            state.set_vmcr(current.vmcr());
            for (index, value) in current.apr().iter().copied().enumerate() {
                assert!(state.set_apr(index, value));
            }
            state
                .list_registers_mut()
                .copy_from_slice(current.list_registers());
        }
        Ok(())
    }

    fn retire_emulated_interrupt(
        &self,
        vcpu: GicVcpuId,
        intid: IntId,
    ) -> Result<(), GicV3BackendError> {
        if self.fail_retire.swap(false, Ordering::AcqRel) {
            return Err(GicV3BackendError::new(
                "retire interrupt",
                "injected retirement failure",
            ));
        }
        self.retired.lock().unwrap().push((vcpu, intid));
        Ok(())
    }
}
