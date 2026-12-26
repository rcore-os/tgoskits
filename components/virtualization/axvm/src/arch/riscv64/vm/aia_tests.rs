//! RISC-V device planning and guest firmware on the AIA runtime target.

use super::{
    super::fdt::{install_aia, validate_imsic_host},
    plan_devices,
};
use crate::{
    AxVmError,
    boot::fdt::core::tree::FdtTree,
    config::{
        AxVMConfig, AxVMConfigParams, HostAddressAssignment, PassthroughInterrupt, PhysCpuList,
    },
};

#[axtest::axtest]
fn aia_preserves_interrupt_consumers_across_the_controller_change() {
    let mut guest = FdtTree::from_bytes(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vcpu-runtime/riscv64/legacy-fault.dtb"
    )))
    .unwrap();
    let controller = guest.inner().get_by_path_id("/soc/plic@c000000").unwrap();
    let phandle = guest.node_phandle(controller).unwrap().unwrap();
    let intc = guest
        .inner()
        .get_by_path_id("/cpus/cpu@8/interrupt-controller")
        .unwrap();
    let cpu = guest.node_phandle(intc).unwrap().unwrap();
    for (path, name, values) in [
        ("/soc/bus", "interrupt-parent", &[phandle][..]),
        ("/soc/bus/device", "interrupts", &[5, 6]),
        (
            "/soc/mixed",
            "interrupts-extended",
            &[phandle, 7, cpu, 9, phandle, 8],
        ),
    ] {
        let id = guest.ensure_path(path).unwrap();
        let mut property = fdt_edit::Property::new(name, vec![]);
        property.set_u32_ls(values);
        guest.set_property(id, property).unwrap();
    }
    let profile = crate::machine::GuestPlicProfile {
        node_path: "/soc/plic@c000000".into(),
        node_phandle: Some(phandle),
        base: 0xc000000,
        length: 0x5000,
    };
    let original = guest.finish();
    assert!(matches!(
        install_aia(63, &original, &profile, &Default::default(), &[]),
        Err(AxVmError::InvalidConfig { .. })
    ));
    let mut modern = FdtTree::from_bytes(&original).unwrap();
    let hart = modern.inner().get_by_path_id("/cpus/cpu@8").unwrap();
    modern
        .set_property(
            hart,
            fdt_edit::Property::new("riscv,isa-extensions", b"sstc\0ssaia\0".to_vec()),
        )
        .unwrap();
    install_aia(63, &modern.finish(), &profile, &Default::default(), &[]).unwrap();
    let mut guest = FdtTree::from_bytes(&original).unwrap();
    let hart = guest.inner().get_by_path_id("/cpus/cpu@8").unwrap();
    guest
        .set_property(
            hart,
            crate::boot::fdt::core::tree::prop_string(
                "riscv,isa",
                "rv64imafdc_zicsr_zifencei_ssaia_sstc",
            ),
        )
        .unwrap();
    guest.ensure_path("/soc/plic@c000000/child").unwrap();
    guest.ensure_path("/soc/plic@c0000000").unwrap();
    let references = [
        (
            "/aliases",
            "intc0",
            "/soc/plic@c000000",
            "/soc/aplic@c000000",
        ),
        (
            "/__symbols__",
            "plic",
            "/soc/plic@c000000",
            "/soc/aplic@c000000",
        ),
        (
            "/__symbols__",
            "child",
            "/soc/plic@c000000/child",
            "/soc/aplic@c000000/child",
        ),
        (
            "/aliases",
            "intc1",
            "/soc/plic@c0000000",
            "/soc/plic@c0000000",
        ),
    ];
    for (path, name, old, _) in references {
        let node = guest.ensure_path(path).unwrap();
        guest
            .set_property(node, crate::boot::fdt::core::tree::prop_string(name, old))
            .unwrap();
    }
    let template = guest.finish();
    let mut conflict = FdtTree::from_bytes(&template).unwrap();
    let hart = conflict.inner().get_by_path_id("/cpus/cpu@8").unwrap();
    conflict
        .set_property(
            hart,
            crate::boot::fdt::core::tree::prop_string("riscv,isa-extensions", "sstc"),
        )
        .unwrap();
    assert!(matches!(
        install_aia(63, &conflict.finish(), &profile, &Default::default(), &[]),
        Err(AxVmError::InvalidConfig { .. })
    ));
    let bytes = install_aia(63, &template, &profile, &Default::default(), &[]).unwrap();
    let output = FdtTree::from_bytes(&bytes).unwrap();
    let destination = "/soc/aplic@c000000";
    for (path, name, _, expected) in references {
        let node = output.inner().get_by_path(path).unwrap();
        assert_eq!(
            node.as_node().get_property(name).unwrap().as_str(),
            Some(expected)
        );
        assert!(output.inner().get_by_path_id(expected).is_some());
    }
    let mut occupied = FdtTree::from_bytes(&template).unwrap();
    occupied.ensure_path(destination).unwrap();
    assert!(matches!(
        install_aia(63, &occupied.finish(), &profile, &Default::default(), &[]),
        Err(AxVmError::InvalidConfig { .. })
    ));
    for (path, name, expected) in [
        ("/soc/imsics@c004000", "riscv,num-ids", &[63][..]),
        ("/soc/serial@10000000", "interrupts", &[10, 4][..]),
        ("/soc/bus/device", "interrupts", &[5, 4, 6, 4]),
        (
            "/soc/mixed",
            "interrupts-extended",
            &[phandle, 7, 4, cpu, 9, phandle, 8, 4],
        ),
    ] {
        let node = output.inner().get_by_path_id(path).unwrap();
        let property = output
            .inner()
            .node(node)
            .unwrap()
            .get_property(name)
            .unwrap();
        assert_eq!(
            property.get_u32_iter().collect::<Vec<_>>(),
            expected,
            "{path}"
        );
    }

    // A nexus using the old provider width must not survive untranslated.
    let mut nexus = FdtTree::from_bytes(&template).unwrap();
    let bus = nexus.ensure_path("/soc/nexus").unwrap();
    for (name, values) in [
        ("#address-cells", &[0][..]),
        ("#interrupt-cells", &[1]),
        ("interrupt-map", &[1, phandle, 5]),
    ] {
        let mut prop = fdt_edit::Property::new(name, vec![]);
        prop.set_u32_ls(values);
        nexus.set_property(bus, prop).unwrap();
    }
    assert!(matches!(
        install_aia(63, &nexus.finish(), &profile, &Default::default(), &[]),
        Err(AxVmError::InvalidConfig { .. })
    ));
}

#[axtest::axtest]
fn aia_requires_a_pinned_private_controller_and_a_guest_file() {
    use axvm_types::InterruptTriggerMode;

    use crate::boot::fdt::core::try_get_host_fdt;
    let _manager = crate::VmManager::new().unwrap();
    let pinned = || PhysCpuList::new(1, None, Some(vec![1]));
    let mut catalog = crate::ConfiguredDeviceCatalog::new();
    crate::machine::register_devices(&mut catalog).unwrap();
    let catalog = std::sync::Arc::new(catalog);
    let mut config = AxVMConfig::new(AxVMConfigParams {
        phys_cpu_ls: pinned(),
        virtual_device_catalog: catalog.clone(),
        ..Default::default()
    });
    config.virtual_aia = Some(validate_imsic_host(0, try_get_host_fdt().unwrap()).unwrap());
    plan_devices(
        &config,
        &config.phys_cpu_ls().get_vcpu_affinities_pcpu_ids(),
    )
    .unwrap();

    // A valid firmware description cannot substitute for a hart probe.
    let real = config.virtual_aia.unwrap();
    config.virtual_aia = Some(super::super::GuestImsic { max_id: 63, ..real });
    assert!(matches!(
        plan_devices(
            &config,
            &config.phys_cpu_ls().get_vcpu_affinities_pcpu_ids()
        ),
        Err(AxVmError::Unsupported { .. })
    ));
    config.phys_cpu_ls = PhysCpuList::new(1, None, Some(vec![1 << 63]));
    config.virtual_aia = Some(super::super::GuestImsic { cpu: 63, ..real });
    assert!(matches!(
        plan_devices(
            &config,
            &config.phys_cpu_ls().get_vcpu_affinities_pcpu_ids()
        ),
        Err(AxVmError::Unsupported { .. })
    ));
    config.virtual_aia = Some(real);
    config.phys_cpu_ls = pinned();

    let reject = |config: &AxVMConfig| {
        assert!(matches!(
            plan_devices(config, &config.phys_cpu_ls().get_vcpu_affinities_pcpu_ids()),
            Err(AxVmError::InvalidConfig { .. })
        ));
    };
    for placement in [
        PhysCpuList::new(2, None, Some(vec![1, 2])),
        PhysCpuList::new(1, None, None),
        PhysCpuList::new(1, None, Some(vec![3])),
    ] {
        config.phys_cpu_ls = placement;
        reject(&config);
    }
    config.phys_cpu_ls = pinned();
    config
        .add_pass_through_irqs([PassthroughInterrupt {
            source: 1,
            host_controller: 1,
            trigger: InterruptTriggerMode::LevelTriggered,
            controller_trigger: None,
        }])
        .unwrap();
    reject(&config);
    let mut mapped = AxVMConfig::new(AxVMConfigParams {
        phys_cpu_ls: pinned(),
        virtual_device_catalog: catalog,
        pass_through_addresses: vec![HostAddressAssignment {
            base_gpa: 0x10001000,
            length: 4096,
        }],
        ..Default::default()
    });
    mapped.virtual_aia = config.virtual_aia;
    reject(&mapped);

    // Work on a private copy of the real host FDT, never the boot image.
    let mut host = FdtTree::from_bytes(try_get_host_fdt().unwrap()).unwrap();
    let files = host
        .inner()
        .iter_node_ids()
        .filter(|&id| {
            host.inner()
                .node(id)
                .unwrap()
                .compatibles()
                .any(|c| c == "qemu,imsics")
        })
        .collect::<Vec<_>>();
    assert!(!files.is_empty());
    let mut invalid = FdtTree::from_bytes(try_get_host_fdt().unwrap()).unwrap();
    for &id in &files {
        invalid
            .set_property(id, fdt_edit::Property::new("riscv,num-guest-ids", vec![]))
            .unwrap();
        for (name, value) in [("riscv,num-ids", 511), ("riscv,num-guest-ids", 63)] {
            let mut prop = fdt_edit::Property::new(name, vec![]);
            prop.set_u32_ls(&[value]);
            host.set_property(id, prop).unwrap();
        }
    }
    assert!(validate_imsic_host(0, &invalid.finish()).is_err());
    assert_eq!(validate_imsic_host(0, &host.finish()).unwrap().max_id, 63);
    let mut host = FdtTree::from_bytes(try_get_host_fdt().unwrap()).unwrap();
    for id in files {
        host.inner_mut()
            .node_mut(id)
            .unwrap()
            .remove_property("riscv,guest-index-bits");
    }
    assert!(matches!(
        validate_imsic_host(0, &host.finish()),
        Err(AxVmError::InvalidConfig { .. })
    ));
}
