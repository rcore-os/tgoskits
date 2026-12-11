use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use axdevice::*;
use axdevice_base::*;
use axvm::*;
use axvmconfig::{GuestConfig, VirtualDeviceRequest};

// Host tests link AxVM without a bare-metal linker script. These symbols only
// satisfy platform code that is unreachable from this graph-level test.
#[unsafe(no_mangle)]
pub extern "C" fn STACK_SIZE() {}

#[unsafe(no_mangle)]
pub static PAGE_SIZE: u8 = 0;

#[unsafe(no_mangle)]
pub static __PERCPU_TEMPLATE_ALIGN_START: u8 = 0;

#[unsafe(no_mangle)]
pub static __PERCPU_TEMPLATE_ALIGN_END: u8 = 0;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockLikeOptions {
    capacity: String,
}

static BUILT: Mutex<Vec<(u64, usize, String)>> = Mutex::new(Vec::new());

const BLOCK_LIKE_REGISTRATION: ConfiguredModelRegistration = ConfiguredModelRegistration {
    model: "virtio-blk-like",
    create: create_block_like,
};

fn create_block_like(
    id: DeviceNodeId,
    request: &VirtualDeviceRequest,
    context: &DeviceInstantiationContext,
) -> Result<DeviceNodeSpec, ConfiguredDeviceError> {
    let options = request
        .deserialize_options::<BlockLikeOptions>()
        .map_err(|error| ConfiguredDeviceError::InvalidOptions {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: error.to_string(),
        })?;
    let controller =
        context
            .default_wired_controller()
            .ok_or_else(|| ConfiguredDeviceError::Instantiation {
                device: request.id.clone(),
                model: request.model.clone(),
                detail: "architecture has no default wired interrupt domain".into(),
            })?;
    let dependency = context
        .default_wired_controller_node()
        .expect("the controller ID and graph dependency are one capability")
        .clone();
    Ok(DeviceNodeSpec::virtual_device(
        id,
        Arc::new(BlockLikeModel {
            capacity: options.capacity,
            controller,
        }),
    )
    .with_dependency(dependency))
}

struct BlockLikeModel {
    capacity: String,
    controller: InterruptControllerId,
}

impl DeviceModel for BlockLikeModel {
    fn requirements(&self) -> axdevice::DeviceManagerResult<DeviceRequirements> {
        DeviceRequirements::new()
            .with_mmio(
                ResourceSlot::new("registers")?,
                0x1000,
                0x1000,
                ResourceRequest::Auto,
            )?
            .with_wired_irq(
                ResourceSlot::new("irq")?,
                self.controller,
                InterruptTrigger::LevelTriggered,
                InterruptSharing::Exclusive,
                ResourceRequest::Auto,
            )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        let registers = ResourceSlot::new("registers").unwrap();
        let interrupt = ResourceSlot::new("irq").unwrap();
        DeviceFirmwareSpec::interfaces(
            Some(vec![FdtContributionSpec::Conventional(
                FdtNodeSpec::new("virtio")
                    .with_compatible("virtio,mmio")
                    .with_register(registers.clone())
                    .with_interrupt(interrupt.clone()),
            )]),
            Some(vec![AcpiContributionSpec::Conventional(
                AcpiDeviceSpec::new_indexed("VB", "LNRO0005")
                    .with_register(registers)
                    .with_interrupt(interrupt),
            )]),
        )
    }

    fn build(
        &self,
        context: &mut DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<DeviceBundle> {
        let (base, _) = context.mmio(&ResourceSlot::new("registers")?)?;
        let irq = context.irq(&ResourceSlot::new("irq")?)?;
        BUILT
            .lock()
            .unwrap()
            .push((base, irq.input().value(), self.capacity.clone()));
        Ok(DeviceBundle::new())
    }
}

struct TestController;
struct TestSink;

impl WiredIrqSink for TestSink {
    fn set_level(&self, _input: ControllerInputId, _asserted: bool) -> IrqResult {
        Ok(())
    }

    fn pulse(&self, _input: ControllerInputId) -> IrqResult {
        Ok(())
    }
}

impl VirtualInterruptController for TestController {
    fn id(&self) -> InterruptControllerId {
        InterruptControllerId::new(0)
    }

    fn wired_input(
        &self,
        input: ControllerInputId,
        trigger: InterruptTrigger,
    ) -> IrqResult<WiredIrqInput> {
        Ok(WiredIrqInput::new(
            self.id(),
            input,
            trigger,
            Arc::new(TestSink),
        ))
    }
}

struct ControllerModel;

impl DeviceModel for ControllerModel {
    fn requirements(&self) -> axdevice::DeviceManagerResult<DeviceRequirements> {
        Ok(DeviceRequirements::new())
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::None
    }

    fn build(
        &self,
        _context: &mut DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<DeviceBundle> {
        let controller: Arc<dyn VirtualInterruptController> = Arc::new(TestController);
        Ok(DeviceBundle::from_registration(
            DeviceRegistration::InterruptController(ControllerRegistration::new(
                InterruptControllerId::new(0),
                controller,
            )),
        ))
    }
}

#[test]
fn configured_dyn_models_share_graph_metadata_and_runtime_resources() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "data1"
model = "virtio-blk-like"
capacity = "40GiB"

[[devices.virtual]]
id = "data0"
model = "virtio-blk-like"
capacity = "20GiB"
"#,
    )
    .unwrap();
    BUILT.lock().unwrap().clear();
    let mut catalog = ConfiguredDeviceCatalog::new();
    catalog
        .register(module_path!(), BLOCK_LIKE_REGISTRATION)
        .unwrap();

    let controller_id = DeviceNodeId::new("controller").unwrap();
    let context = DeviceInstantiationContext::new()
        .with_default_wired_controller(controller_id.clone(), InterruptControllerId::new(0));
    let mut graph = DeviceGraphBuilder::new();
    graph
        .add(DeviceNodeSpec::virtual_device(
            controller_id.clone(),
            Arc::new(ControllerModel),
        ))
        .unwrap();
    for request in &config.devices.virtual_devices {
        let node = catalog.instantiate_node(request, &context).unwrap();
        graph.add(node).unwrap();
    }

    let mut pools = ResourcePools::new();
    pools.add_auto_mmio(0x1000_0000..0x1001_0000).unwrap();
    pools
        .add_auto_controller_inputs(
            InterruptControllerId::new(0),
            ControllerInputId::new(32)..ControllerInputId::new(40),
        )
        .unwrap();
    let graph = graph.declare().unwrap().resolve(pools).unwrap();

    for node in graph
        .nodes()
        .filter(|node| node.id().as_str().starts_with("data"))
    {
        let firmware = node.firmware();
        let [FdtContributionSpec::Conventional(fdt)] = firmware.fdt().unwrap() else {
            panic!("block-like model must expose one conventional FDT node");
        };
        let [AcpiContributionSpec::Conventional(acpi)] = firmware.acpi().unwrap() else {
            panic!("block-like model must expose one conventional ACPI node");
        };
        assert_eq!(fdt.node_name(), "virtio");
        assert_eq!(fdt.compatible(), ["virtio,mmio"]);
        assert_eq!(acpi.hid(), Some("LNRO0005"));
        let resources = graph.resources_for(node.id()).unwrap();
        assert!(resources.mmio(&fdt.register_slots()[0]).is_ok());
        assert!(resources.wired_irq(&fdt.interrupt_slots()[0]).is_ok());
    }

    let mut runtime = axdevice::DeviceRuntimeBuilder::new(Default::default());
    for node in graph.nodes() {
        runtime
            .build_graph_node(node, graph.resource_plan())
            .unwrap();
    }
    runtime.finish(graph.resource_plan()).unwrap();

    let mut built = BUILT.lock().unwrap().clone();
    built.sort_by_key(|entry| entry.0);
    assert_eq!(
        built,
        vec![
            (0x1000_0000, 32, "20GiB".into()),
            (0x1000_1000, 33, "40GiB".into()),
        ]
    );
}

#[test]
fn axvm_catalog_rejects_removed_ivc_channel() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "ivc0"
model = "ivc-channel"
"#,
    )
    .unwrap();
    let request = config.devices.virtual_device_requests().first().unwrap();
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();
    assert!(matches!(
        catalog.instantiate_node(request, &DeviceInstantiationContext::new()),
        Err(ConfiguredDeviceError::UnknownVirtualDeviceModel { model }) if model == "ivc-channel"
    ));
}

#[test]
fn axvm_catalog_owns_common_virtio_models() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk0"
model = "virtio-blk"
backend = "ramdisk"
capacity = "2MiB"

[[devices.virtual]]
id = "net0"
model = "virtio-net"
guest_mac = [2, 0, 0, 0, 0, 1]
"#,
    )
    .unwrap();
    let context = DeviceInstantiationContext::new().with_default_wired_controller(
        DeviceNodeId::new("controller").unwrap(),
        InterruptControllerId::new(0),
    );
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();

    assert!(
        catalog
            .instantiate_node(&config.devices.virtual_devices[0], &context)
            .is_ok()
    );
    assert!(
        catalog
            .instantiate_node(&config.devices.virtual_devices[1], &context)
            .is_ok()
    );
}

#[test]
fn virtio_net_guest_mac_is_optional_but_validated_when_present() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "net0"
model = "virtio-net"

[[devices.virtual]]
id = "net1"
model = "virtio-net"
guest_mac = [2, 0, 0, 0, 0, 1]
"#,
    )
    .unwrap();
    let context = DeviceInstantiationContext::new().with_default_wired_controller(
        DeviceNodeId::new("controller").unwrap(),
        InterruptControllerId::new(0),
    );
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();

    // Omitting `guest_mac` must still instantiate; the address is chosen later
    // at build time.
    assert!(
        catalog
            .instantiate_node(&config.devices.virtual_devices[0], &context)
            .is_ok()
    );
    assert!(
        catalog
            .instantiate_node(&config.devices.virtual_devices[1], &context)
            .is_ok()
    );

    let invalid = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "net2"
model = "virtio-net"
guest_mac = [1, 0, 0, 0, 0, 1]
"#,
    )
    .unwrap();
    assert!(matches!(
        catalog.instantiate_node(&invalid.devices.virtual_devices[0], &context),
        Err(ConfiguredDeviceError::InvalidOptions { .. })
    ));
}

#[test]
fn virtio_blk_pci_requires_architecture_pci_host() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk0"
model = "virtio-blk"
transport = "pci"
backend = "ramdisk"
"#,
    )
    .unwrap();
    let context = DeviceInstantiationContext::new().with_default_wired_controller(
        DeviceNodeId::new("controller").unwrap(),
        InterruptControllerId::new(0),
    );
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();

    let result = catalog.instantiate_node(&config.devices.virtual_devices[0], &context);
    assert!(matches!(
        result,
        Err(ConfiguredDeviceError::Instantiation { .. })
    ));
}

#[test]
fn virtio_blk_pci_declares_a_host_bound_function() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk0"
model = "virtio-blk"
transport = "pci"
backend = "ramdisk"
capacity = "1MiB"
read_only = true
"#,
    )
    .unwrap();
    let context = DeviceInstantiationContext::new()
        .with_default_wired_controller(
            DeviceNodeId::new("controller").unwrap(),
            InterruptControllerId::new(0),
        )
        .with_default_pci_host_key(PciHostKey::new("x86-q35").unwrap());
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();

    let node = catalog
        .instantiate_node(&config.devices.virtual_devices[0], &context)
        .unwrap();
    let mut builder = DeviceGraphBuilder::new();
    builder
        .add(DeviceNodeSpec::firmware_only(
            DeviceNodeId::new("controller").unwrap(),
        ))
        .unwrap();
    builder.add(node).unwrap();
    let requests = builder.requests().unwrap();
    let requirements = requests[1].requirements();
    assert!(requirements.entries().is_empty());
    assert_eq!(
        requirements.pci_function().unwrap().host(),
        &PciHostKey::new("x86-q35").unwrap()
    );
}

#[test]
fn virtio_blk_pci_accepts_file_options_before_vm_identity_and_rejects_unknown_options() {
    let file_config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk0"
model = "virtio-blk"
transport = "pci"
backend = "file"
path = "/tmp/disk0.img"
filesystem = "ext4"
"#,
    )
    .unwrap();
    let unknown_config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk1"
model = "virtio-blk"
backend = "ramdisk"
unknown = true
"#,
    )
    .unwrap();
    let context = DeviceInstantiationContext::new()
        .with_default_wired_controller(
            DeviceNodeId::new("controller").unwrap(),
            InterruptControllerId::new(0),
        )
        .with_default_pci_host_key(PciHostKey::new("x86-q35").unwrap());
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();

    assert!(
        catalog
            .instantiate_node(&file_config.devices.virtual_devices[0], &context)
            .is_ok()
    );
    assert!(matches!(
        catalog.instantiate_node(&unknown_config.devices.virtual_devices[0], &context),
        Err(ConfiguredDeviceError::InvalidOptions { .. })
    ));
}

#[test]
fn virtio_blk_default_transport_keeps_mmio_requirements() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk0"
model = "virtio-blk"
backend = "ramdisk"
"#,
    )
    .unwrap();
    let context = DeviceInstantiationContext::new().with_default_wired_controller(
        DeviceNodeId::new("controller").unwrap(),
        InterruptControllerId::new(0),
    );
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();
    let node = catalog
        .instantiate_node(&config.devices.virtual_devices[0], &context)
        .unwrap();
    let mut builder = DeviceGraphBuilder::new();
    builder
        .add(DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("controller").unwrap(),
            Arc::new(ControllerModel),
        ))
        .unwrap();
    builder.add(node).unwrap();
    let node_id = DeviceNodeId::new("disk0").unwrap();
    let requests = builder.requests().unwrap();
    let requirements = requests[1].requirements();
    assert!(requirements.pci_function().is_none());
    assert_eq!(requirements.entries().len(), 2);

    let mut pools = ResourcePools::new();
    pools.add_auto_mmio(0x1000_0000..0x1002_0000).unwrap();
    pools
        .add_auto_controller_inputs(
            InterruptControllerId::new(0),
            ControllerInputId::new(32)..ControllerInputId::new(33),
        )
        .unwrap();
    let graph = builder.declare().unwrap().resolve(pools).unwrap();
    let resolved_node = graph
        .nodes()
        .find(|node| node.id() == &node_id)
        .expect("default virtio-blk node is present in the resolved graph");
    let [FdtContributionSpec::Conventional(fdt)] = resolved_node.firmware().fdt().unwrap() else {
        panic!("default virtio-blk must expose one conventional FDT node");
    };
    let [AcpiContributionSpec::Conventional(acpi)] = resolved_node.firmware().acpi().unwrap()
    else {
        panic!("default virtio-blk must expose one conventional ACPI node");
    };
    let registers = ResourceSlot::new("mmio").unwrap();
    let irq = ResourceSlot::new("irq").unwrap();
    assert_eq!(fdt.node_name(), "virtio_mmio");
    assert_eq!(fdt.compatible(), ["virtio,mmio"]);
    assert_eq!(fdt.register_slots(), [registers.clone()]);
    assert_eq!(fdt.interrupt_slots(), [irq.clone()]);
    assert_eq!(acpi.hid(), Some("LNRO0005"));
    assert_eq!(acpi.register_slots(), [registers.clone()]);
    assert_eq!(acpi.interrupt_slots(), [irq.clone()]);
    let resources = graph.resources_for(&node_id).unwrap();
    assert_eq!(resources.mmio(&registers).unwrap(), (0x1000_0000, 0x200));
    assert_eq!(resources.wired_irq(&irq).unwrap().input().value(), 32);

    let mut runtime = DeviceRuntimeBuilder::new(Default::default());
    for graph_node in graph.nodes() {
        runtime
            .build_graph_node(graph_node, graph.resource_plan())
            .unwrap();
    }
    runtime.finish(graph.resource_plan()).unwrap();
}

#[test]
fn configured_catalog_rejects_ambiguous_or_untyped_requests() {
    let mut catalog = ConfiguredDeviceCatalog::new();
    catalog.register("first", BLOCK_LIKE_REGISTRATION).unwrap();
    assert!(matches!(
        catalog.register("second", BLOCK_LIKE_REGISTRATION),
        Err(ConfiguredDeviceError::DuplicateModel { .. })
    ));

    let context = DeviceInstantiationContext::new().with_default_wired_controller(
        DeviceNodeId::new("controller").unwrap(),
        InterruptControllerId::new(0),
    );
    let unknown = VirtualDeviceRequest {
        id: "unknown0".into(),
        model: "not-registered".into(),
        options: toml::Table::new(),
    };
    assert!(matches!(
        catalog.instantiate_node(&unknown, &context),
        Err(ConfiguredDeviceError::UnknownVirtualDeviceModel { .. })
    ));

    let invalid = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "data0"
model = "virtio-blk-like"
capacity = 20
"#,
    )
    .unwrap();
    assert!(matches!(
        catalog.instantiate_node(&invalid.devices.virtual_devices[0], &context),
        Err(ConfiguredDeviceError::InvalidOptions { .. })
    ));

    let unknown_option = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "data0"
model = "virtio-blk-like"
capacity = "20GiB"
cache = "writeback"
"#,
    )
    .unwrap();
    assert!(matches!(
        catalog.instantiate_node(&unknown_option.devices.virtual_devices[0], &context),
        Err(ConfiguredDeviceError::InvalidOptions { .. })
    ));
}

#[test]
fn axvm_common_registration_rolls_back_the_complete_batch() {
    let conflicting_registration = ConfiguredModelRegistration {
        model: "ivshmem-pci",
        create: create_block_like,
    };
    let mut catalog = ConfiguredDeviceCatalog::new();
    catalog
        .register("preexisting-owner", conflicting_registration)
        .unwrap();

    assert!(matches!(
        axvm::machine::register_devices(&mut catalog),
        Err(ConfiguredDeviceError::DuplicateModel { .. })
    ));

    let serial = VirtualDeviceRequest {
        id: "serial0".into(),
        model: "pl011-mmio".into(),
        options: toml::Table::new(),
    };
    assert!(matches!(
        catalog.instantiate_node(&serial, &DeviceInstantiationContext::new()),
        Err(ConfiguredDeviceError::UnknownVirtualDeviceModel { .. })
    ));
}

/// Records whether the assembly handed this build the stage-2 update port.
struct WriterProbe {
    saw_writer: Arc<AtomicBool>,
}

impl Default for WriterProbe {
    fn default() -> Self {
        Self {
            saw_writer: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl DeviceModel for WriterProbe {
    fn requirements(&self) -> axdevice::DeviceManagerResult<DeviceRequirements> {
        Ok(DeviceRequirements::new())
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::None
    }

    fn build(
        &self,
        context: &mut DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<DeviceBundle> {
        self.saw_writer
            .store(context.stage2_remap().is_some(), Ordering::SeqCst);
        Ok(DeviceBundle::new())
    }
}

struct IdleWriter;

impl Stage2Remap for IdleWriter {
    fn update(
        &self,
        _owner: &DeviceNodeId,
        _revoke: &[GpaRange],
        _commit: &[DirectMapping],
    ) -> Result<(), DeviceError> {
        Ok(())
    }

    fn diagnose(&self, _gpa: u64) -> Option<DirectMappingFault> {
        None
    }
}

fn probe_graph(probe: Arc<WriterProbe>) -> ResolvedDeviceGraph {
    let mut graph = DeviceGraphBuilder::new();
    graph
        .add(DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("probe").unwrap(),
            probe,
        ))
        .unwrap();
    graph
        .declare()
        .unwrap()
        .resolve(ResourcePools::new())
        .unwrap()
}

fn config_graph(config: &GuestConfig) -> ResolvedDeviceGraph {
    let context = DeviceInstantiationContext::new().with_default_wired_controller(
        DeviceNodeId::new("controller").unwrap(),
        InterruptControllerId::new(0),
    );
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog).unwrap();
    let mut graph = DeviceGraphBuilder::new();
    graph
        .add(DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("controller").unwrap(),
            Arc::new(ControllerModel),
        ))
        .unwrap();
    for request in &config.devices.virtual_devices {
        graph
            .add(catalog.instantiate_node(request, &context).unwrap())
            .unwrap();
    }
    let mut pools = ResourcePools::new();
    pools.add_auto_mmio(0x1000_0000..0x1002_0000).unwrap();
    pools
        .add_auto_controller_inputs(
            InterruptControllerId::new(0),
            ControllerInputId::new(32)..ControllerInputId::new(64),
        )
        .unwrap();
    graph.declare().unwrap().resolve(pools).unwrap()
}

/// The pool suite profile is the shape this stage must stop issuing the port for.
#[test]
fn pool_profile_plan_declares_no_runtime_direct_mapping_writer() {
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../test-suit/axvisor/qemu/aarch64/general/sh/pool-guest-1.toml"
    ))
    .expect("the pool case fixture is part of the repository");
    let config = GuestConfig::from_toml(&raw).unwrap();
    let graph = config_graph(&config);
    assert!(graph.host_mappings().next().is_none());
    assert!(!graph.declares_runtime_direct_mapping_writer());
}

fn build_without_port(graph: &ResolvedDeviceGraph) -> (DeviceRuntime, usize) {
    let mut runtime = DeviceRuntimeBuilder::new(Default::default());
    for node in graph.nodes() {
        runtime
            .build_graph_node(node, graph.resource_plan())
            .unwrap();
    }
    let requests = runtime.stage2_port_requests();
    (runtime.finish(graph.resource_plan()).unwrap(), requests)
}

#[test]
fn a_withheld_assembly_hands_no_writer_to_the_build_context() {
    let probe = Arc::new(WriterProbe::default());
    let graph = probe_graph(probe.clone());
    assert!(!graph.declares_runtime_direct_mapping_writer());
    let (devices, requests) = build_without_port(&graph);
    assert!(
        !probe.saw_writer.load(Ordering::SeqCst),
        "a withheld assembly must not hand the stage-2 update port to a build"
    );
    assert_eq!(
        requests, 1,
        "a build that asks for the withheld port must be counted, so nonissuance cannot be \
         claimed for a device that needed it"
    );
    assert!(devices.direct_mappings().is_empty());
}

#[test]
fn a_software_only_assembly_asks_for_no_port() {
    let config = GuestConfig::from_toml(
        r#"
[devices]
[[devices.virtual]]
id = "disk0"
model = "virtio-blk"
backend = "ramdisk"
capacity = "1MiB"
"#,
    )
    .unwrap();
    let graph = config_graph(&config);
    assert!(!graph.declares_runtime_direct_mapping_writer());
    let (devices, requests) = build_without_port(&graph);
    assert_eq!(
        requests, 0,
        "a software-only assembly must leave the withheld port unrequested"
    );
    assert!(devices.direct_mappings().is_empty());
}

#[test]
fn an_issued_port_still_reaches_the_build_context() {
    let issued = Arc::new(WriterProbe::default());
    let graph = probe_graph(issued.clone());
    let mut runtime = DeviceRuntimeBuilder::new(Default::default())
        .with_stage2_remap(Arc::new(IdleWriter) as Arc<dyn Stage2Remap>);
    for node in graph.nodes() {
        runtime
            .build_graph_node(node, graph.resource_plan())
            .unwrap();
    }
    assert_eq!(runtime.stage2_port_requests(), 1);
    runtime.finish(graph.resource_plan()).unwrap();
    assert!(
        issued.saw_writer.load(Ordering::SeqCst),
        "a writer-capable assembly keeps the legacy update port"
    );
}
