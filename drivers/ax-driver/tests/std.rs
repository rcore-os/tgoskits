pub mod common;

extern crate alloc;

use ax_driver::{
    BindingInfo, BindingIrq, BindingIrqSource, Error, FdtIrqSpec, binding_info_from_acpi_route,
};
use irq_framework::{
    AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, HwIrq, IrqDomainId, IrqId,
    IrqSource,
};
use rdrive::{DeviceId, ProbeError, error::DriverError, probe::OnProbeError};

fn route() -> AcpiGsiRoute {
    AcpiGsiRoute {
        gsi: 33,
        vector: 44,
        controller: AcpiGsiController::IoApic,
        controller_id: 1,
        controller_address: 0xfec0_0000,
        controller_input: 5,
        trigger: AcpiIrqTrigger::Level,
        polarity: AcpiIrqPolarity::ActiveLow,
    }
}

#[test]
fn ax_driver_binding_info_handles_empty_legacy_and_explicit_irq_ids() {
    let empty = BindingInfo::empty();
    assert!(empty.irq().is_none());
    assert_eq!(empty.irq_num(), None);
    assert!(empty.irq_sources().is_empty());

    let legacy = BindingInfo::with_irq(Some(5)).unwrap();
    assert_eq!(legacy.irq_num(), Some(5));
    assert_eq!(legacy.irq_num_for_source(0), Some(5));
    assert!(legacy.irq_cloned().unwrap().irq_id().is_some());

    let id = IrqId::new(IrqDomainId(7), HwIrq(9));
    let explicit = BindingInfo::with_irq_id(Some(id));
    assert_eq!(explicit.irq_cloned(), Some(BindingIrq::id(id)));
    assert_eq!(explicit.irq_for_source_cloned(0), Some(BindingIrq::id(id)));
    assert_eq!(explicit.irq_num(), None);
}

#[test]
fn ax_driver_binding_info_tracks_multiple_named_irq_sources() {
    let first = BindingIrq::acpi_gsi(33);
    let second = BindingIrq::acpi_gsi_route(route());
    let info = BindingInfo::with_irq_sources([(1, first.clone()), (2, second.clone())]);

    assert_eq!(info.irq_sources().len(), 2);
    assert_eq!(info.irq_for_source(1), Some(&first));
    assert_eq!(info.irq_for_source_cloned(2), Some(second));
    assert_eq!(info.irq(), Some(&first));
    assert_eq!(info.irq_for_source(99), None);
}

#[test]
fn ax_driver_binding_irq_sources_convert_to_framework_sources() {
    let gsi = BindingIrqSource::acpi_gsi(19);
    assert_eq!(gsi.as_irq_source(), Some(IrqSource::AcpiGsi(19)));

    let route_source = BindingIrqSource::acpi_gsi_route(route());
    assert_eq!(
        route_source.as_irq_source(),
        Some(IrqSource::AcpiGsiRoute(route()))
    );

    let controller = DeviceId::from(7);
    let fdt = BindingIrqSource::fdt_interrupt_with_controller(controller, alloc::vec![1, 2, 3]);
    assert_eq!(fdt.as_irq_source(), None);
    assert_eq!(
        BindingIrq::fdt_interrupt_with_controller(controller, alloc::vec![4, 5]),
        BindingIrq::Source(BindingIrqSource::FdtInterrupt(FdtIrqSpec {
            controller,
            cells: alloc::vec![4, 5],
        }))
    );
}

#[test]
fn ax_driver_converts_rdif_intc_acpi_routes_without_losing_metadata() {
    for (controller, expected) in [
        (
            rdif_intc::AcpiGsiController::PchPic,
            AcpiGsiController::PchPic,
        ),
        (
            rdif_intc::AcpiGsiController::LioPic,
            AcpiGsiController::LioPic,
        ),
    ] {
        let rdif_route = rdif_intc::AcpiGsiRoute {
            gsi: 77,
            vector: 88,
            controller,
            controller_id: 2,
            controller_address: 0x1000,
            controller_input: 9,
            trigger: rdif_intc::AcpiIrqTrigger::Edge,
            polarity: rdif_intc::AcpiIrqPolarity::ActiveHigh,
        };

        let source = BindingIrqSource::from(rdif_route);
        let converted = match source.as_irq_source().unwrap() {
            IrqSource::AcpiGsiRoute(route) => route,
            _ => panic!("expected route source"),
        };
        assert_eq!(converted.gsi, rdif_route.gsi);
        assert_eq!(converted.vector, rdif_route.vector);
        assert_eq!(converted.controller, expected);
        assert_eq!(converted.controller_id, rdif_route.controller_id);
        assert_eq!(converted.controller_address, rdif_route.controller_address);
        assert_eq!(converted.controller_input, rdif_route.controller_input);
        assert_eq!(converted.trigger, AcpiIrqTrigger::Edge);
        assert_eq!(converted.polarity, AcpiIrqPolarity::ActiveHigh);

        let info = binding_info_from_acpi_route("mock", Some(rdif_route)).unwrap();
        assert_eq!(info.irq_cloned(), Some(BindingIrq::Source(source)));
    }
}

#[test]
fn ax_driver_error_conversions_preserve_driver_and_probe_categories() {
    let driver_error = Error::from(DriverError::Unsupported("mock"));
    assert!(matches!(driver_error, Error::Driver(_)));

    let probe_error = Error::from(ProbeError::Unsupported("mock-probe"));
    assert!(matches!(probe_error, Error::Probe(_)));

    let on_probe = Error::from(ProbeError::from(OnProbeError::NotMatch));
    assert!(matches!(on_probe, Error::Probe(_)));
}

#[test]
fn bind_direct_rejects_non_power_of_two_boundary() {
    use core::num::NonZeroU64;

    use dma_api::{
        DirectWindow, DirectWindows, DmaAddr, DmaCoherency, DmaConstraints, DmaError, DmaPhysAddr,
    };

    let window = DirectWindow::new(
        DmaPhysAddr::new(0x1000),
        DmaAddr::from(0x1000),
        NonZeroU64::new(0x4000).unwrap(),
    )
    .unwrap();
    let windows = DirectWindows::new(vec![window]).unwrap();
    let constraints = DmaConstraints::new(0x4fff).with_boundary(3000);
    // SAFETY: This synthetic coherent requester sees exactly the identity
    // window above. No buffer is allocated or handed to real hardware.
    let result = unsafe { axklib::dma::bind_direct(windows, DmaCoherency::Coherent, constraints) };
    assert!(matches!(
        result.err(),
        Some(DmaError::BoundaryCross { boundary: 3000, .. })
    ));
}
