//! x86 Q35 PCI host provider and runtime adapters.

use std::sync::Arc;

use axdevice::*;
use axdevice_base::{ControllerInputId, InterruptControllerId, InterruptSharing, InterruptTrigger};

pub(super) const PCI_HOST_NODE: &str = "pci-host";
// OVMF uses PcdPciExpressBaseAddress before a guest OS can read MCFG.
// Keep the sole virtual ECAM frontend at that address for every boot mode.
pub(super) const PCI_ECAM_BASE: u64 = 0xe000_0000;
pub(super) const PCI_ECAM_SIZE: u64 = 0x1000_0000;
pub(super) const PCI_MEMORY_BASE: u64 = 0xc000_0000;
pub(super) const PCI_MEMORY_SIZE: u64 = 0x1000_0000;
const CONFIG_SLOT: &str = "config-ports";
const ECAM_SLOT: &str = "ecam";
// OVMF uses its build-time Q35 PCIEXBAR before consuming the guest MCFG.
const OVMF_ECAM_BASE: u64 = 0xe000_0000;
const OVMF_ECAM_SLOT: &str = "ovmf-ecam";
const MEMORY_SLOT: &str = "memory-aperture";
const PCIEXBAR_OFFSET: u16 = 0x60;
const PCIEXBAR_SIZE: u16 = 8;
const PCIEXBAR_VALUE: u64 = PCI_ECAM_BASE | 1;

pub(super) fn host_key() -> PciHostKey {
    PciHostKey::new("x86-q35").expect("static x86 PCI host key is valid")
}

pub(super) fn provider(ovmf: bool) -> DeviceManagerResult<PciHostProvider> {
    let host_id = DeviceNodeId::new(PCI_HOST_NODE)?;
    let model: Arc<dyn DeviceModel> = Arc::new(X86PciHostModel {
        host_id: host_id.clone(),
        ovmf,
    });
    let node = DeviceNodeSpec::virtual_device(host_id.clone(), model);
    let provider = PciHostProvider::new(host_key(), node, ResourceSlot::new(MEMORY_SLOT)?)
        .with_intx_router(
            PciIntxRouter::new(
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
            .with_controller_dependency(DeviceNodeId::new("ioapic")?),
        )
        .with_platform_function(q35_host_function(host_id.clone())?)?
        .with_platform_function(lpc_function()?)?;
    Ok(provider)
}

struct X86PciHostModel {
    host_id: DeviceNodeId,
    ovmf: bool,
}

impl DeviceModel for X86PciHostModel {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        let requirements = DeviceRequirements::new()
            .with_pio(
                ResourceSlot::new(CONFIG_SLOT)?,
                X86PciConfigFrontend::PORT_SIZE,
                1,
                ResourceRequest::Fixed(X86PciConfigFrontend::PORT_BASE),
            )?
            .with_mmio(
                ResourceSlot::new(ECAM_SLOT)?,
                PCI_ECAM_SIZE,
                PCI_ECAM_SIZE,
                ResourceRequest::Fixed(PCI_ECAM_BASE),
            )?
            .with_mmio(
                ResourceSlot::new(MEMORY_SLOT)?,
                PCI_MEMORY_SIZE,
                PCI_MEMORY_SIZE,
                ResourceRequest::Fixed(PCI_MEMORY_BASE),
            )?;
        if self.ovmf {
            requirements.with_mmio(
                ResourceSlot::new(OVMF_ECAM_SLOT)?,
                PCI_ECAM_SIZE,
                PCI_ECAM_SIZE,
                ResourceRequest::Fixed(OVMF_ECAM_BASE),
            )
        } else {
            Ok(requirements)
        }
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::interfaces(
            None,
            Some(std::vec![AcpiContributionSpec::PciHostBridge(
                AcpiDeviceSpec::new("PCI0", "PNP0A03")
                    .with_register(ResourceSlot::new(CONFIG_SLOT).expect("static slot is valid"))
                    .with_register(ResourceSlot::new(ECAM_SLOT).expect("static slot is valid"))
                    .with_register(ResourceSlot::new(MEMORY_SLOT).expect("static slot is valid")),
            )]),
        )
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let config = context.pio(CONFIG_SLOT)?;
        let ecam = context.mmio(ECAM_SLOT)?;
        let memory = context.mmio(MEMORY_SLOT)?;
        if config
            != (
                X86PciConfigFrontend::PORT_BASE,
                X86PciConfigFrontend::PORT_SIZE,
            )
            || ecam != (PCI_ECAM_BASE, PCI_ECAM_SIZE)
            || memory != (PCI_MEMORY_BASE, PCI_MEMORY_SIZE)
        {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build x86 PCI host",
                detail: "resolved PCI host resources differ from the Q35 provider".into(),
            });
        }
        let topology = context
            .pci_host_topology()
            .ok_or_else(|| DeviceManagerError::InvalidState {
                operation: "build x86 PCI host",
                detail: "resolved graph did not attach PCI topology metadata".into(),
            })?
            .clone();
        let root = Arc::new(PciRootState::new(topology));
        let binding = Arc::new(PciRootBinding::new(self.host_id.clone(), root.clone()));
        let mut bundle = DeviceBundle::new();
        bundle.add_device(Arc::new(X86PciConfigFrontend::new(binding.clone())));
        bundle.add_device(Arc::new(PciEcamConfigFrontend::try_new(
            ecam.0,
            ecam.1,
            binding.clone(),
        )?));
        if self.ovmf {
            let (base, size) = context.mmio(OVMF_ECAM_SLOT)?;
            bundle.add_device(Arc::new(PciEcamConfigFrontend::try_new(
                base,
                size,
                binding.clone(),
            )?));
        }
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

fn q35_host_function(id: DeviceNodeId) -> PciResult<PciFunctionSpec> {
    let mut function = PciFunctionSpec::new(
        id,
        PciEndpointIdentity::new(0x8086, 0x29c0, PciClass::new(0x06, 0x00, 0x00)),
    )
    .with_bdf(ResourceRequest::Fixed(PciBdf::new(
        PciSegment::new(0),
        0,
        0,
        0,
    )?));
    // This provider owns a fixed ECAM mapping, so expose PCIEXBAR as active and
    // read-only rather than allowing guest writes to diverge from the graph.
    for (offset, value) in
        (PCIEXBAR_OFFSET..PCIEXBAR_OFFSET + PCIEXBAR_SIZE).zip(PCIEXBAR_VALUE.to_le_bytes())
    {
        function = function.with_platform_config_byte(ConfigOffset::new(offset)?, value, 0)?;
    }
    Ok(function)
}

fn lpc_function() -> PciResult<PciFunctionSpec> {
    let id = DeviceNodeId::new("q35-lpc").expect("static Q35 LPC identity is valid");
    PciFunctionSpec::new(
        id,
        PciEndpointIdentity::new(0x8086, 0x2918, PciClass::new(0x06, 0x01, 0x00)),
    )
    .with_bdf(ResourceRequest::Fixed(PciBdf::new(
        PciSegment::new(0),
        0,
        0x1f,
        0,
    )?))
    .with_platform_config_byte(ConfigOffset::new(0x0e)?, 0x80, 0)?
    .with_platform_config_byte(ConfigOffset::new(0x40)?, 0x01, 0x80)?
    .with_platform_config_byte(ConfigOffset::new(0x41)?, 0, 0xff)?
    .with_platform_config_byte(ConfigOffset::new(0x44)?, 0, 0x87)
}

#[cfg(test)]
mod tests {
    use axdevice_base::{AccessWidth, BusKind, DeviceAccess, DeviceVcpuId};

    use super::*;

    #[test]
    fn provider_builds_the_host_and_platform_functions_without_an_endpoint() {
        let mut graph = DeviceGraphBuilder::new();
        graph
            .add(DeviceNodeSpec::firmware_only(
                DeviceNodeId::new("ioapic").unwrap(),
            ))
            .unwrap();
        graph.register_pci_host(provider(false).unwrap()).unwrap();
        let mut pools = ResourcePools::new();
        pools
            .allow_fixed_pio(
                X86PciConfigFrontend::PORT_BASE
                    ..X86PciConfigFrontend::PORT_BASE + X86PciConfigFrontend::PORT_SIZE,
            )
            .unwrap();
        pools
            .allow_fixed_mmio(PCI_MEMORY_BASE..PCI_MEMORY_BASE + PCI_MEMORY_SIZE)
            .unwrap();
        pools
            .allow_fixed_mmio(PCI_ECAM_BASE..PCI_ECAM_BASE + PCI_ECAM_SIZE)
            .unwrap();
        let graph = graph.declare().unwrap().resolve(pools).unwrap();
        let topology = graph.pci_topology(&host_key()).unwrap();
        assert_eq!(topology.functions().count(), 2);
        assert_eq!(
            topology.memory_aperture(),
            &(PCI_MEMORY_BASE..PCI_MEMORY_BASE + PCI_MEMORY_SIZE)
        );
        assert_eq!(
            graph
                .resources_for(&DeviceNodeId::new(PCI_HOST_NODE).unwrap())
                .unwrap()
                .mmio(&ResourceSlot::new(ECAM_SLOT).unwrap())
                .unwrap(),
            (PCI_ECAM_BASE, PCI_ECAM_SIZE)
        );

        let mut runtime = DeviceRuntimeBuilder::new(RuntimeAccessPorts::new());
        for node in graph.nodes() {
            runtime
                .build_graph_node(node, graph.resource_plan())
                .unwrap();
        }
        let runtime = runtime.finish(graph.resource_plan()).unwrap();
        let ecam_access = DeviceAccess::new(
            DeviceVcpuId::new(0),
            BusKind::Mmio,
            PCI_ECAM_BASE + u64::from(PCIEXBAR_OFFSET),
            AccessWidth::Dword,
        );
        assert_eq!(
            runtime.try_read(&ecam_access).unwrap(),
            Some(PCIEXBAR_VALUE)
        );
        assert!(
            runtime
                .try_write(&ecam_access, 0, None)
                .unwrap()
                .require_complete()
                .unwrap()
        );
        assert_eq!(
            runtime.try_read(&ecam_access).unwrap(),
            Some(PCIEXBAR_VALUE)
        );
    }
}
