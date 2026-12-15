//! AArch64 generic-ECAM host construction and resolved firmware view.

use core::ops::Range;
use std::sync::Arc;

use axdevice::*;

use crate::{
    AxVmError, AxVmResult,
    boot::fdt::{
        core::pci::{GuestPciHost, PCI_BUS_ZERO_ECAM_SIZE},
        device::{ResolvedFdtSpecial, ResolvedFdtSpecialKind},
    },
    config::AxVMConfig,
};

const PCI_HOST_ID: &str = "pci-host";
const PCI_HOST_KEY: &str = "aarch64-ecam";
const ECAM_SLOT: &str = "ecam";
const MEMORY_SLOT: &str = "memory-aperture";
const PCI_MEMORY_APERTURE_SIZE: u64 = 0x0400_0000;
const PCI_RESOURCE_PAGE_SIZE: u64 = 0x1000;

pub(super) fn host_key() -> PciHostKey {
    PciHostKey::new(PCI_HOST_KEY).expect("static AArch64 PCI host key is valid")
}

#[cfg(test)]
pub(super) fn provider(controller: &DeviceNodeId) -> DeviceManagerResult<PciHostProvider> {
    provider_with_memory_aperture(
        controller,
        PCI_MEMORY_APERTURE_SIZE,
        PCI_MEMORY_APERTURE_SIZE,
    )
}

pub(super) fn provider_for_requests(
    controller: &DeviceNodeId,
    requests: &[DevicePlanRequest],
    inherited_reserved: &[(usize, usize)],
) -> DeviceManagerResult<PciHostProvider> {
    let (memory_size, memory_alignment) = memory_aperture_for_requests(requests)?;
    let provider = provider_with_memory_aperture(controller, memory_size, memory_alignment)?;
    if memory_size <= PCI_MEMORY_APERTURE_SIZE {
        return Ok(provider);
    }
    let exclusions = inherited_reserved
        .iter()
        .map(|&(base, length)| {
            let start = u64::try_from(base).map_err(|_| DeviceManagerError::InvalidConfig {
                operation: "scope expanded AArch64 PCI aperture",
                detail: format!("reserved base {base:#x} does not fit u64"),
            })?;
            let length = u64::try_from(length).map_err(|_| DeviceManagerError::InvalidConfig {
                operation: "scope expanded AArch64 PCI aperture",
                detail: format!("reserved length {length:#x} does not fit u64"),
            })?;
            let end = start
                .checked_add(length)
                .filter(|_| length != 0)
                .ok_or_else(|| DeviceManagerError::InvalidConfig {
                    operation: "scope expanded AArch64 PCI aperture",
                    detail: format!("reserved range {start:#x}+{length:#x} is invalid"),
                })?;
            Ok::<Range<u64>, DeviceManagerError>(start..end)
        })
        .collect::<DeviceManagerResult<Vec<_>>>()?;
    provider.with_auto_mmio_exclusions(exclusions)
}

fn provider_with_memory_aperture(
    controller: &DeviceNodeId,
    memory_size: u64,
    memory_alignment: u64,
) -> DeviceManagerResult<PciHostProvider> {
    let host_id = DeviceNodeId::new(PCI_HOST_ID)?;
    let model: Arc<dyn DeviceModel> = Arc::new(Aarch64PciHostModel {
        host_id: host_id.clone(),
        memory_size,
        memory_alignment,
    });
    let node = DeviceNodeSpec::virtual_device(host_id, model).with_dependency(controller.clone());
    Ok(PciHostProvider::new(
        host_key(),
        node,
        ResourceSlot::new(MEMORY_SLOT)?,
    ))
}

fn memory_aperture_for_requests(requests: &[DevicePlanRequest]) -> DeviceManagerResult<(u64, u64)> {
    let host = host_key();
    let mut required_size = 0u64;
    let mut required_alignment = PCI_MEMORY_APERTURE_SIZE;
    for request in requests {
        let Some(function) = request.requirements().pci_function() else {
            continue;
        };
        if function.host() != &host {
            continue;
        }
        for bar in function.bars() {
            required_size = required_size.checked_add(bar.size()).ok_or_else(|| {
                DeviceManagerError::InvalidConfig {
                    operation: "size AArch64 PCI memory aperture",
                    detail: format!(
                        "typed BAR sizes for host {host} overflow u64 while processing {}",
                        request.id()
                    ),
                }
            })?;
            required_alignment = required_alignment.max(bar.size());
        }
    }
    let page_aligned_size = required_size
        .checked_add(PCI_RESOURCE_PAGE_SIZE - 1)
        .map(|size| size & !(PCI_RESOURCE_PAGE_SIZE - 1))
        .ok_or_else(|| DeviceManagerError::InvalidConfig {
            operation: "size AArch64 PCI memory aperture",
            detail: format!("typed BAR footprint for host {host} overflows u64"),
        })?;
    // Guests may allocate smaller BARs before a larger BAR whose alignment
    // creates an internal hole. A power-of-two aperture keeps one aligned slot
    // available for that allocation order while preserving the 64 MiB default.
    let required_size = if page_aligned_size > PCI_MEMORY_APERTURE_SIZE {
        page_aligned_size
            .checked_next_power_of_two()
            .ok_or_else(|| DeviceManagerError::InvalidConfig {
                operation: "size AArch64 PCI memory aperture",
                detail: format!("power-of-two typed BAR footprint for host {host} overflows u64"),
            })?
    } else {
        PCI_MEMORY_APERTURE_SIZE
    };
    Ok((required_size, required_alignment))
}

struct Aarch64PciHostModel {
    host_id: DeviceNodeId,
    memory_size: u64,
    memory_alignment: u64,
}

impl DeviceModel for Aarch64PciHostModel {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        DeviceRequirements::new()
            .with_mmio(
                ResourceSlot::new(ECAM_SLOT)?,
                PCI_BUS_ZERO_ECAM_SIZE,
                PCI_BUS_ZERO_ECAM_SIZE,
                ResourceRequest::Auto,
            )?
            .with_mmio(
                ResourceSlot::new(MEMORY_SLOT)?,
                self.memory_size,
                self.memory_alignment,
                ResourceRequest::Auto,
            )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::interfaces(
            Some(vec![FdtContributionSpec::PciHostBridge(
                FdtNodeSpec::new("pci")
                    .with_compatible("pci-host-ecam-generic")
                    .with_register(ResourceSlot::new(ECAM_SLOT).expect("static ECAM slot is valid"))
                    .with_register(
                        ResourceSlot::new(MEMORY_SLOT).expect("static memory slot is valid"),
                    ),
            )]),
            None,
        )
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let ecam = context.mmio(ECAM_SLOT)?;
        let memory = context.mmio(MEMORY_SLOT)?;
        let memory_end =
            memory
                .0
                .checked_add(memory.1)
                .ok_or_else(|| DeviceManagerError::InvalidConfig {
                    operation: "build AArch64 PCI host",
                    detail: "resolved PCI memory aperture overflows u64".into(),
                })?;
        let topology = context
            .pci_host_topology()
            .ok_or_else(|| DeviceManagerError::InvalidState {
                operation: "build AArch64 PCI host",
                detail: "resolved graph did not attach PCI topology metadata".into(),
            })?
            .clone();
        if ecam.1 != PCI_BUS_ZERO_ECAM_SIZE
            || ecam.0 & (PCI_BUS_ZERO_ECAM_SIZE - 1) != 0
            || topology.memory_aperture() != &(memory.0..memory_end)
        {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build AArch64 PCI host",
                detail: "resolved PCI host resources differ from the AArch64 provider".into(),
            });
        }

        let root = Arc::new(PciRootState::new(topology));
        let binding = Arc::new(PciRootBinding::new(self.host_id.clone(), root));
        let mut bundle = DeviceBundle::new();
        // The AArch64 device-write exit can hold its own instruction retirement
        // across a control wait, so this host registers its ECAM frontend as the
        // runtime's owned config target: a write that prepared such a transition
        // comes back from the selected device instead of being published here.
        bundle.add_pci_ecam_config(Arc::new(PciEcamConfigFrontend::try_new(
            ecam.0,
            ecam.1,
            binding.clone(),
        )?))?;
        bundle.add_device(Arc::new(PciMemoryApertureDevice::new(
            memory.0,
            memory.1,
            binding.clone(),
        )));
        bundle.add_lifecycle(Arc::new(PciRootLifecycle::new(binding.clone())));
        bundle.provide_service::<PciRootBindingKey>(binding)?;
        Ok(bundle)
    }
}

#[derive(Debug)]
pub(super) struct Aarch64PciPlan {
    firmware: GuestPciHost,
}

impl Aarch64PciPlan {
    pub(super) fn resolve(
        config: &AxVMConfig,
        graph: &ResolvedDeviceGraph,
        specials: &mut Vec<ResolvedFdtSpecial>,
    ) -> AxVmResult<Option<Self>> {
        let mut hosts = specials
            .iter()
            .enumerate()
            .filter(|(_, special)| special.kind == ResolvedFdtSpecialKind::PciHostBridge);
        let host_index = hosts.next().map(|(index, _)| index);
        if hosts.next().is_some() {
            return Err(AxVmError::unsupported(
                "resolve AArch64 PCI firmware",
                "multiple PCI host contributions",
            ));
        }
        let topology = graph.pci_topology(&host_key());
        let (Some(topology), Some(host_index)) = (topology, host_index) else {
            if topology.is_some() || host_index.is_some() {
                return Err(AxVmError::invalid_config(
                    "AArch64 PCI topology and firmware contribution must exist together",
                ));
            }
            return Ok(None);
        };
        let host = &specials[host_index];
        let host_id = DeviceNodeId::new(&host.id)?;
        if topology
            .functions()
            .any(|function| function.host() != &host_id)
            || !topology
                .functions()
                .any(|function| function.owner() != &host_id)
        {
            return Err(AxVmError::invalid_config(
                "AArch64 PCI contribution does not own the resolved endpoint topology",
            ));
        }
        if config.image_config().dtb_load_gpa.is_none() {
            return Err(AxVmError::unsupported(
                "create AArch64 virtual PCI host",
                "configured PCI endpoints require a guest DTB; UEFI/ACPI PCI is not implemented",
            ));
        }

        let [ecam, memory] = host.registers.as_slice() else {
            return Err(AxVmError::invalid_config(
                "AArch64 PCI contribution requires ECAM and memory windows",
            ));
        };
        let firmware = GuestPciHost::new(*ecam, *memory)?;
        if host.node_name != "pci"
            || host.compatible.as_slice() != ["pci-host-ecam-generic"]
            || !host.interrupts.is_empty()
            || !host.properties.is_empty()
            || memory.1 < PCI_MEMORY_APERTURE_SIZE
            || !memory.1.is_multiple_of(PCI_RESOURCE_PAGE_SIZE)
            || topology.memory_aperture() != &(memory.0..memory.0 + memory.1)
        {
            return Err(AxVmError::invalid_config(
                "AArch64 PCI contribution differs from the runtime host",
            ));
        }
        specials.remove(host_index);
        Ok(Some(Self { firmware }))
    }

    pub(super) const fn firmware(&self) -> GuestPciHost {
        self.firmware
    }
}

#[cfg(test)]
mod tests {
    use axdevice_base::{
        Device, DeviceAccess, DeviceContext, DeviceError, DeviceResult, InterruptControllerId,
        ItsId, LpiId, MsiDeviceId, MsiEventId, Resource,
    };
    use axvm_types::{AddressSpacePolicy, GuestPhysAddr};

    use super::*;
    use crate::{
        config::{AxVMConfigParams, PhysCpuList, VMImageConfig},
        vm::prepare::device_plan::VmDevicePlan,
    };

    struct TestEndpointModel;
    struct TestAutoMmioModel {
        size: u64,
    }
    struct TestMsiEndpointModel {
        device: u16,
        its: ItsId,
    }
    struct TestLargeEndpointModel {
        register_bar_size: u64,
        msix_bar_size: u64,
        bar2_size: u64,
    }
    struct TestFunction;

    impl DeviceModel for TestEndpointModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            let bar = PciMemoryBar::new(PciBarIndex::new(2)?, 0x1_0000)?;
            let function = PciFunctionRequirement::new(
                host_key(),
                PciEndpointIdentity::new(0x1234, 0x5678, PciClass::new(0x05, 0, 0)),
            )
            .with_bar(bar)?;
            DeviceRequirements::new().with_pci_function(function)
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::None
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            let mut bundle = DeviceBundle::new();
            bundle.add_pci_function(Arc::new(TestFunction))?;
            Ok(bundle)
        }
    }

    impl DeviceModel for TestAutoMmioModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            DeviceRequirements::new().with_mmio(
                ResourceSlot::new("registers")?,
                self.size,
                0x1000,
                ResourceRequest::Auto,
            )
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::None
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            Ok(DeviceBundle::new())
        }
    }

    impl DeviceModel for TestMsiEndpointModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            let function = PciFunctionRequirement::new(
                host_key(),
                PciEndpointIdentity::new(0x1234, self.device, PciClass::new(0x05, 0, 0)),
            );
            let msi = MsiResourceRequest::new(
                InterruptControllerId::new(0),
                self.its,
                1,
                ResourceRequest::Auto,
                ResourceRequest::Auto,
                ResourceRequest::Auto,
            )?;
            DeviceRequirements::new()
                .with_pci_function(function)?
                .with_msi(ResourceSlot::new("msi")?, msi)
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::None
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            let mut bundle = DeviceBundle::new();
            bundle.add_pci_function(Arc::new(TestFunction))?;
            Ok(bundle)
        }
    }

    impl DeviceModel for TestLargeEndpointModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            let register = PciMemoryBar::new(PciBarIndex::new(0)?, self.register_bar_size)?;
            let msix = PciMemoryBar::new(PciBarIndex::new(1)?, self.msix_bar_size)?;
            let shared = PciMemoryBar::new(PciBarIndex::new(2)?, self.bar2_size)?.prefetchable();
            let function = PciFunctionRequirement::new(
                host_key(),
                PciEndpointIdentity::new(0x1234, 0x5678, PciClass::new(0xff, 0, 0)),
            )
            .with_bar(register)?
            .with_bar(msix)?
            .with_bar(shared)?;
            DeviceRequirements::new().with_pci_function(function)
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::None
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            let mut bundle = DeviceBundle::new();
            bundle.add_pci_function(Arc::new(TestFunction))?;
            Ok(bundle)
        }
    }

    impl Device for TestFunction {
        fn name(&self) -> &str {
            "aarch64-test-pci"
        }

        fn resources(&self) -> &[Resource] {
            &[]
        }

        fn read(
            &self,
            _access: &DeviceAccess,
            _context: &mut dyn DeviceContext,
        ) -> DeviceResult<u64> {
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

    impl PciFunction for TestFunction {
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
    }

    fn config(with_dtb: bool) -> AxVMConfig {
        AxVMConfig::new(AxVMConfigParams {
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            image_config: VMImageConfig {
                dtb_load_gpa: with_dtb.then(|| GuestPhysAddr::from_usize(0x4000_0000)),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn pci_auto_mmio_search_end() -> u64 {
        super::super::resource_pools::PCI_AUTO_MMIO_SEARCH_EXTENSION.end
    }

    fn resolve_plan(
        config: &AxVMConfig,
        graph: &ResolvedDeviceGraph,
    ) -> AxVmResult<Option<Aarch64PciPlan>> {
        let mut firmware = crate::boot::fdt::device::resolve_fdt_firmware(graph)?;
        Aarch64PciPlan::resolve(config, graph, &mut firmware.specials)
    }

    fn device_plan(
        with_endpoint: bool,
        reservations: &[(&str, core::ops::Range<u64>)],
    ) -> AxVmResult<VmDevicePlan> {
        let extra_nodes = with_endpoint
            .then(|| {
                DeviceNodeSpec::virtual_device(
                    DeviceNodeId::new("endpoint0").unwrap(),
                    Arc::new(TestEndpointModel),
                )
            })
            .into_iter()
            .collect();
        device_plan_with_nodes(&config(with_endpoint), extra_nodes, reservations)
    }

    fn auto_mmio_device_plan(
        config: &AxVMConfig,
        reservations: &[(&str, core::ops::Range<u64>)],
    ) -> AxVmResult<VmDevicePlan> {
        device_plan_with_nodes(
            config,
            std::vec![DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("auto-mmio0").unwrap(),
                Arc::new(TestAutoMmioModel { size: 0x1000 }),
            )],
            reservations,
        )
    }

    fn device_plan_with_nodes(
        config: &AxVMConfig,
        extra_nodes: std::vec::Vec<DeviceNodeSpec>,
        reservations: &[(&str, core::ops::Range<u64>)],
    ) -> AxVmResult<VmDevicePlan> {
        let controller = DeviceNodeId::new("vgic").unwrap();
        let mut nodes = std::vec![DeviceNodeSpec::firmware_only(controller.clone())];
        nodes.extend(extra_nodes);
        let mut pools = super::super::resource_pools::create_auto_mmio_pools()?;
        for (owner, range) in reservations {
            pools.reserve_mmio((*owner).to_string(), range.clone())?;
        }
        VmDevicePlan::with_optional_pci_host_for_vm(
            config,
            nodes,
            &[],
            pools,
            provider(&controller)?,
            super::super::resource_pools::PCI_AUTO_MMIO_SEARCH_EXTENSION.clone(),
        )
    }

    fn msi_device_plan(endpoints: &[(&str, ItsId)]) -> VmDevicePlan {
        let config = config(true);
        let controller = DeviceNodeId::new("vgic").unwrap();
        let mut nodes = std::vec![DeviceNodeSpec::firmware_only(controller.clone())];
        nodes.extend(endpoints.iter().enumerate().map(|(index, (id, its))| {
            DeviceNodeSpec::virtual_device(
                DeviceNodeId::new(*id).unwrap(),
                Arc::new(TestMsiEndpointModel {
                    device: u16::try_from(index + 1).unwrap(),
                    its: *its,
                }),
            )
        }));

        let interrupt_controller = InterruptControllerId::new(0);
        let mut pools = super::super::resource_pools::create_auto_mmio_pools().unwrap();
        for its in [ItsId::new(0), ItsId::new(1)] {
            pools
                .add_auto_msi_domain(
                    interrupt_controller,
                    its,
                    MsiDeviceId::new(0)..MsiDeviceId::new(0x100),
                    MsiEventId::new(0)..MsiEventId::new(0x100),
                    LpiId::new(0x8000)..LpiId::new(0x8100),
                )
                .unwrap();
        }
        VmDevicePlan::with_optional_pci_host_for_vm(
            &config,
            nodes,
            &[],
            pools,
            provider(&controller).unwrap(),
            super::super::resource_pools::PCI_AUTO_MMIO_SEARCH_EXTENSION.clone(),
        )
        .unwrap()
    }

    fn sized_pci_device_plan(
        bar2_size: u64,
        inherited_reserved: &[(usize, usize)],
    ) -> VmDevicePlan {
        pci_endpoint_plan(0x1000, 0x4000, bar2_size, inherited_reserved)
    }

    /// Plans one PCI host for an endpoint with the given BAR inventory.
    fn pci_endpoint_plan(
        register_bar_size: u64,
        msix_bar_size: u64,
        bar2_size: u64,
        inherited_reserved: &[(usize, usize)],
    ) -> VmDevicePlan {
        let config = config(true);
        let controller = DeviceNodeId::new("vgic").unwrap();
        let nodes = std::vec![
            DeviceNodeSpec::firmware_only(controller.clone()),
            DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("large-endpoint").unwrap(),
                Arc::new(TestLargeEndpointModel {
                    register_bar_size,
                    msix_bar_size,
                    bar2_size,
                }),
            ),
        ];
        let pools = super::super::resource_pools::create_auto_mmio_pools().unwrap();
        let provider_controller = controller.clone();
        let inherited_reserved = inherited_reserved.to_vec();
        VmDevicePlan::with_sized_optional_pci_host_for_vm(
            &config,
            nodes,
            &[],
            pools,
            host_key(),
            move |requests| {
                provider_for_requests(&provider_controller, requests, &inherited_reserved)
            },
            super::super::resource_pools::PCI_AUTO_MMIO_SEARCH_EXTENSION.clone(),
        )
        .unwrap()
    }

    fn two_its_profile() -> crate::machine::GuestGicProfile {
        use crate::machine::{
            GuestGicCpuRegion, GuestGicProfile, GuestGicRedistributorProfile, GuestItsProfile,
            GuestMmioRegion,
        };

        GuestGicProfile {
            compatible: "arm,gic-v3".into(),
            node_path: "/interrupt-controller@8000000".into(),
            node_phandle: Some(1),
            distributor: GuestMmioRegion {
                base: 0x0800_0000,
                length: 0x1_0000,
            },
            cpu_region: GuestGicCpuRegion::Redistributors(GuestGicRedistributorProfile {
                regions: std::vec![GuestMmioRegion {
                    base: 0x080a_0000,
                    length: 0x2_0000,
                }],
                stride: 0x2_0000,
            }),
            its: std::vec![
                GuestItsProfile {
                    id: ItsId::new(0),
                    node_path: "/its@8080000".into(),
                    node_phandle: Some(3),
                    registers: GuestMmioRegion {
                        base: 0x0808_0000,
                        length: 0x2_0000,
                    },
                },
                GuestItsProfile {
                    id: ItsId::new(1),
                    node_path: "/its@8082000".into(),
                    node_phandle: Some(7),
                    registers: GuestMmioRegion {
                        base: 0x0808_2000,
                        length: 0x2_0000,
                    },
                },
            ],
        }
    }

    #[test]
    fn endpoint_resolves_one_generic_ecam_firmware_view_and_runtime_root() {
        let devices = device_plan(true, &[]).unwrap();
        let graph = devices.graph();
        let ids = graph
            .nodes()
            .map(|node| node.id().as_str())
            .collect::<std::vec::Vec<_>>();
        assert_eq!(ids, ["vgic", "pci-host", "endpoint0"]);

        let plan = resolve_plan(&config(true), graph).unwrap().unwrap();
        let firmware = plan.firmware();
        assert_eq!(firmware.ecam_base(), 0x0b00_0000);
        assert_eq!(firmware.memory_base(), 0x0c00_0000);
        assert_eq!(firmware.memory_size(), PCI_MEMORY_APERTURE_SIZE);

        let mut runtime = DeviceRuntimeBuilder::new(RuntimeAccessPorts::new());
        for node in graph.nodes() {
            runtime
                .build_graph_node(node, graph.resource_plan())
                .unwrap();
        }
        runtime.finish(graph.resource_plan()).unwrap();
    }

    /// Shared Orange Pi 5 Plus AxVisor guest profile.
    const ZEPHYR_BOARD_FRAGMENT: &str = include_str!(concat!(
        "../../../../../apps/zephyr/ivshmem/samples/common/boards/",
        "orangepi_5_plus_rk3588_axvisor.dtsi"
    ));
    /// QEMU Cortex-A53 test-suit guest overlay.
    const ZEPHYR_QEMU_OVERLAY: &str = include_str!(concat!(
        "../../../../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/zephyr/",
        "qemu_cortex_a53_axvisor.overlay"
    ));
    /// Benchmark sample overlay: it widens the shared profile's memory window.
    const ZEPHYR_BENCHMARK_OVERLAY: &str = include_str!(concat!(
        "../../../../../apps/zephyr/ivshmem/samples/benchmark/boards/",
        "orangepi_5_plus_rk3588.overlay"
    ));

    /// Zephyr guests link their devicetree before AxVisor builds the runtime
    /// FDT, so their fragments hardcode the guest-visible PCI windows. Both the
    /// ECAM window and the memory aperture of every fragment must equal what the
    /// AArch64 auto-MMIO planning hands to the first PCI root of that VM.
    #[test]
    fn zephyr_guest_pci_windows_match_the_planned_windows() {
        let devices = device_plan(true, &[]).unwrap();
        let (ecam_base, ecam_size, memory_base, memory_size) = planned_pci_windows(devices.graph());
        // A single 0x1_0000 BAR2 keeps the default 64 MiB aperture.
        assert_eq!(ecam_base, 0x0b00_0000);
        assert_eq!(ecam_size, PCI_BUS_ZERO_ECAM_SIZE);
        assert_eq!(memory_base, 0x0c00_0000);
        assert_eq!(memory_size, PCI_MEMORY_APERTURE_SIZE);

        // The board fragment declares both windows with two cells per entry.
        assert_eq!(
            dts_property_cells(
                ZEPHYR_BOARD_FRAGMENT,
                "axvisor_pci_ecam: pci@b000000",
                "reg"
            ),
            [ecam_base, ecam_size]
        );
        assert_eq!(
            dts_property_cells(
                ZEPHYR_BOARD_FRAGMENT,
                "axvisor_pci_ecam: pci@b000000",
                "ranges"
            ),
            [0x0200_0000, 0x0, memory_base, memory_base, 0x0, memory_size]
        );
        // The QEMU overlay patches the stock node with 64-bit cells.
        assert_eq!(
            dts_property_cells(ZEPHYR_QEMU_OVERLAY, "&pcie {", "reg"),
            [0, ecam_base, 0, ecam_size]
        );
        assert_eq!(
            dts_property_cells(ZEPHYR_QEMU_OVERLAY, "&pcie {", "ranges"),
            [
                0x0200_0000,
                0x0,
                memory_base,
                0x0,
                memory_base,
                0x0,
                memory_size
            ]
        );
    }

    /// The Orange Pi 5 Plus benchmark guest describes three message-lane peers
    /// with a `0x0140_6000` owner output, so its real endpoint exposes a 64 MiB
    /// BAR2. BAR0 and BAR1 no longer fit beside that BAR2 inside the default
    /// 64 MiB aperture, so the planner derives a 128 MiB aperture from the
    /// PCI-only extension window. The benchmark overlay must declare exactly
    /// that widened window instead of the shared profile's 0x0c00_0000 one.
    #[test]
    fn benchmark_topology_widens_the_pci_memory_aperture() {
        let profile = LinkProfile::new_message_lanes(3, 0, 0x0140_6000).unwrap();
        assert_eq!(profile.bar2_size(), 0x0400_0000);
        // The benchmark guest's devicetree owns a machine interrupt provider far
        // above the aperture; inheriting it as a reserved range must not move
        // the widened window.
        let inherited_reserved = [(0xfe60_0000usize, 0x1_0000usize)];
        let devices = pci_endpoint_plan(
            REGISTER_PAGE_SIZE,
            MSIX_BAR_SIZE,
            profile.bar2_size(),
            &inherited_reserved,
        );
        let graph = devices.graph();
        let topology = graph.pci_topology(&host_key()).unwrap();
        let aperture = topology.memory_aperture();
        assert_eq!(aperture.start, 0x1000_0000);
        assert_eq!(aperture.end, 0x1800_0000);

        let function = topology
            .function(&DeviceNodeId::new("large-endpoint").unwrap())
            .unwrap();
        let shared = function.bar(PciBarIndex::new(2).unwrap()).unwrap();
        assert_eq!(shared.address(), aperture.start);
        assert_eq!(shared.size(), profile.bar2_size());

        let resolved = resolve_plan(&config(true), graph).unwrap().unwrap();
        let (ecam_base, ecam_size, memory_base, memory_size) = {
            let firmware = resolved.firmware();
            (
                firmware.ecam_base(),
                firmware.ecam_size(),
                firmware.memory_base(),
                firmware.memory_size(),
            )
        };
        assert_eq!(ecam_base, 0x0b00_0000);
        assert_eq!(ecam_size, PCI_BUS_ZERO_ECAM_SIZE);
        assert_eq!(memory_base, aperture.start);
        assert_eq!(memory_size, 0x0800_0000);

        // The benchmark overlay keeps the shared ECAM and overrides only the
        // memory window of the shared profile.
        assert_eq!(
            dts_property_cells(ZEPHYR_BENCHMARK_OVERLAY, "&axvisor_pci_ecam {", "ranges"),
            [0x0200_0000, 0x0, memory_base, memory_base, 0x0, memory_size]
        );
    }

    /// Returns the ECAM and memory-aperture windows planned for the PCI host.
    fn planned_pci_windows(graph: &ResolvedDeviceGraph) -> (u64, u64, u64, u64) {
        let resources = graph
            .resources_for(&DeviceNodeId::new(PCI_HOST_ID).unwrap())
            .unwrap();
        let (ecam_base, ecam_size) = resources
            .mmio(&ResourceSlot::new(ECAM_SLOT).unwrap())
            .unwrap();
        let (memory_base, memory_size) = resources
            .mmio(&ResourceSlot::new(MEMORY_SLOT).unwrap())
            .unwrap();
        (ecam_base, ecam_size, memory_base, memory_size)
    }

    /// Returns the hexadecimal cells of the first `property = <...>` that
    /// follows `anchor`.
    fn dts_property_cells(source: &str, anchor: &str, property: &str) -> std::vec::Vec<u64> {
        let open = format!("{property} = <");
        let block = &source[source.find(anchor).expect("the anchor exists")..];
        let cells = &block[block
            .find(open.as_str())
            .expect("the block declares the property")..];
        let cells = &cells[open.len()..];
        cells[..cells.find('>').expect("the property is closed")]
            .split_whitespace()
            .map(|cell| {
                u64::from_str_radix(cell.trim_start_matches("0x"), 16)
                    .expect("the fragment uses hexadecimal cells")
            })
            .collect()
    }

    #[test]
    fn typed_bar_inventory_sizes_large_pci_apertures_below_four_gib() {
        for (bar2_size, expected_size) in [
            (0x0800_0000u64, 0x1000_0000u64),
            (0x1000_0000u64, 0x2000_0000u64),
        ] {
            let devices = sized_pci_device_plan(bar2_size, &[]);
            let graph = devices.graph();
            let topology = graph.pci_topology(&host_key()).unwrap();
            let aperture = topology.memory_aperture();
            assert_eq!(aperture.start, 0x1000_0000);
            assert_eq!(aperture.end - aperture.start, expected_size);
            assert_eq!(aperture.end, 0x1000_0000 + expected_size);
            assert!(aperture.end <= 1u64 << 32);

            let function = topology
                .function(&DeviceNodeId::new("large-endpoint").unwrap())
                .unwrap();
            let shared = function.bar(PciBarIndex::new(2).unwrap()).unwrap();
            assert_eq!(shared.address(), aperture.start);
            assert_eq!(shared.size(), bar2_size);
            for index in 0..2 {
                let bar = function.bar(PciBarIndex::new(index).unwrap()).unwrap();
                assert!(bar.address() >= aperture.start);
                assert!(bar.address() + bar.size() <= aperture.end);
            }

            let resolved = resolve_plan(&config(true), graph).unwrap().unwrap();
            assert_eq!(resolved.firmware().memory_size(), expected_size);
        }
    }

    #[test]
    fn expanded_pci_aperture_skips_inherited_reserved_window() {
        const BAR2_SIZE: u64 = 0x1000_0000;
        let inherited_reserved = [(0x1000_0000usize, 0x2f00_0000usize)];
        let devices = sized_pci_device_plan(BAR2_SIZE, &inherited_reserved);
        let graph = devices.graph();
        let topology = graph.pci_topology(&host_key()).unwrap();
        let aperture = topology.memory_aperture();

        assert_eq!(aperture.start, 0x4000_0000);
        assert_eq!(aperture.end, 0x6000_0000);
        let reserved_base = inherited_reserved[0].0 as u64;
        let reserved_end = reserved_base + inherited_reserved[0].1 as u64;
        assert!(
            aperture.end <= reserved_base || reserved_end <= aperture.start,
            "the expanded aperture {:#x}..{:#x} must avoid the inherited reserved window \
             {reserved_base:#x}..{reserved_end:#x}",
            aperture.start,
            aperture.end,
        );
        let function = topology
            .function(&DeviceNodeId::new("large-endpoint").unwrap())
            .unwrap();
        let bar2_address = function
            .bar(PciBarIndex::new(2).unwrap())
            .unwrap()
            .address();
        assert_eq!(bar2_address, 0x4000_0000);

        let mut planner =
            crate::layout::GuestRegionPlanner::new(AddressSpacePolicy::Virtualized, 0, 1 << 40)
                .unwrap();
        planner
            .reserve(
                inherited_reserved[0].0,
                inherited_reserved[0].1,
                crate::layout::VmRegionKind::Reserved,
            )
            .unwrap();
        planner
            .reserve(
                usize::try_from(bar2_address).unwrap(),
                0x1000,
                crate::layout::VmRegionKind::Reserved,
            )
            .unwrap();
    }

    #[test]
    fn pci_msi_parent_uses_resolved_endpoint_its_and_rejects_conflicts() {
        let controller = InterruptControllerId::new(0);
        let gic = two_its_profile();

        let mut single_its = gic.clone();
        single_its.its.truncate(1);
        let devices = device_plan(true, &[]).unwrap();
        assert_eq!(
            super::super::firmware_plan::resolve_pci_msi_parent(
                devices.graph(),
                controller,
                &single_its,
            ),
            Ok(Some(3))
        );

        let devices = device_plan(true, &[]).unwrap();
        assert_eq!(
            super::super::firmware_plan::resolve_pci_msi_parent(devices.graph(), controller, &gic),
            Ok(None)
        );

        let devices = msi_device_plan(&[("endpoint0", ItsId::new(1))]);
        assert_eq!(
            super::super::firmware_plan::resolve_pci_msi_parent(devices.graph(), controller, &gic),
            Ok(Some(7))
        );

        let devices =
            msi_device_plan(&[("endpoint0", ItsId::new(0)), ("endpoint1", ItsId::new(1))]);
        let error =
            super::super::firmware_plan::resolve_pci_msi_parent(devices.graph(), controller, &gic)
                .unwrap_err();
        assert!(matches!(&error, AxVmError::ResourceConflict { .. }));
        assert!(error.to_string().contains("generated PCI bus"));
    }

    #[test]
    fn host_without_endpoints_is_not_materialized() {
        let devices = device_plan(false, &[]).unwrap();
        let ids = devices
            .graph()
            .nodes()
            .map(|node| node.id().as_str())
            .collect::<std::vec::Vec<_>>();

        assert_eq!(ids, ["vgic"]);
        assert!(
            resolve_plan(&config(false), devices.graph())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn vm_without_pci_host_limits_auto_mmio_to_legacy_window() {
        const PROVIDED_DTB_STATIC_MMIO_BASE: u64 = 0x1000_0000;

        // This planning-level test intentionally does not parse provided DTB
        // bytes. A static device at 0x1000_0000 is outside memory_regions(),
        // so occupying the legacy window models that unregistered reservation.
        let plan = auto_mmio_device_plan(
            &config(true),
            &[(
                "provided-dtb-low-mmio-occupant",
                0x0b00_0000..PROVIDED_DTB_STATIC_MMIO_BASE,
            )],
        );
        let error = match plan {
            Ok(devices) => {
                let resources = devices
                    .graph()
                    .resources_for(&DeviceNodeId::new("auto-mmio0").unwrap())
                    .unwrap();
                let (base, _) = resources
                    .mmio(&ResourceSlot::new("registers").unwrap())
                    .unwrap();
                panic!(
                    "non-PCI VM allocated automatic MMIO at {base:#x}, beyond the legacy window \
                     ending at {PROVIDED_DTB_STATIC_MMIO_BASE:#x}"
                );
            }
            Err(error) => error,
        };

        let AxVmError::Device { detail, .. } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert!(detail.contains("mmio auto pool is exhausted"));
        assert!(detail.contains("slot registers for auto-mmio0"));
    }

    #[test]
    fn ordinary_auto_mmio_exhausts_the_pci_low_pool_without_using_extension() {
        const ORDINARY_AUTO_MMIO_SIZE: u64 = 0x0100_0000;

        // This is a planning-layer regression rather than a provided-DTB test.
        // Retained static `reg` conflicts belong to the later FDT stage. Here
        // the ordinary device sorts after pci-host, whose ECAM and memory
        // aperture leave less than 16 MiB in the default low pool.
        let controller = DeviceNodeId::new("vgic").unwrap();
        let nodes = std::vec![
            DeviceNodeSpec::firmware_only(controller.clone()),
            DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("endpoint0").unwrap(),
                Arc::new(TestEndpointModel),
            ),
            DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("zz-auto-mmio0").unwrap(),
                Arc::new(TestAutoMmioModel {
                    size: ORDINARY_AUTO_MMIO_SIZE,
                }),
            ),
        ];
        let pools = super::super::resource_pools::create_auto_mmio_pools().unwrap();

        let plan = VmDevicePlan::with_optional_pci_host_for_vm(
            &config(true),
            nodes,
            &[],
            pools,
            provider(&controller).unwrap(),
            super::super::resource_pools::PCI_AUTO_MMIO_SEARCH_EXTENSION.clone(),
        );
        let error = match plan {
            Ok(devices) => {
                let resources = devices
                    .graph()
                    .resources_for(&DeviceNodeId::new("zz-auto-mmio0").unwrap())
                    .unwrap();
                let (base, _) = resources
                    .mmio(&ResourceSlot::new("registers").unwrap())
                    .unwrap();
                panic!("ordinary auto MMIO was allocated at {base:#x} from the PCI host extension");
            }
            Err(error) => error,
        };

        let AxVmError::Device { detail, .. } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert!(detail.contains("mmio auto pool is exhausted"));
        assert!(detail.contains("slot registers for zz-auto-mmio0"));
    }

    #[test]
    fn endpoint_aperture_skips_active_low_mmio_reservations() {
        let devices = device_plan(
            true,
            &[
                ("active-minidump", 0x0c00_0000..0x0e00_0000),
                ("active-cma", 0x1000_0000..0x2000_0000),
            ],
        )
        .unwrap();
        let resources = devices
            .graph()
            .resources_for(&DeviceNodeId::new(PCI_HOST_ID).unwrap())
            .unwrap();

        assert_eq!(
            resources.mmio(&ResourceSlot::new(MEMORY_SLOT).unwrap()),
            Ok((0x2000_0000, PCI_MEMORY_APERTURE_SIZE))
        );
    }

    #[test]
    fn endpoint_aperture_fails_when_no_aligned_window_exists_below_four_gib() {
        let error = device_plan(
            true,
            &[(
                "occupied-32-bit-mmio",
                0x0c00_0000..pci_auto_mmio_search_end(),
            )],
        )
        .err()
        .expect("the PCI aperture must not move above 4 GiB");

        let AxVmError::Device { detail, .. } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert!(detail.contains("auto pool is exhausted"));
        assert!(detail.contains("slot memory-aperture for pci-host"));
    }

    #[test]
    fn endpoint_without_guest_dtb_is_rejected() {
        let devices = device_plan(true, &[]).unwrap();
        let error = resolve_plan(&config(false), devices.graph()).unwrap_err();
        assert!(matches!(error, AxVmError::Unsupported { .. }));
        assert!(error.to_string().contains("require a guest DTB"));
    }
}
