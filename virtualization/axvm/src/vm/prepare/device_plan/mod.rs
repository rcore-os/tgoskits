//! VM-local device graphs created by architecture-owned initialization.

mod passthrough;
mod pools;

use core::ops::Range;
use std::vec::Vec;

use axdevice::*;

use crate::{AxVmResult, config::AxVMConfig};

/// One immutable graph and its one-shot resource claims.
pub(crate) struct VmDevicePlan {
    graph: ResolvedDeviceGraph,
}

/// Selects whether one architecture always materializes its PCI host.
enum PciHostRegistration {
    /// Architectures whose firmware always exposes a PCI host register it
    /// unconditionally.
    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
    Required(PciHostProvider),
    /// Architectures that only expose virtual PCI when a configured endpoint
    /// selects the host key register it on first reference.
    #[cfg(target_arch = "aarch64")]
    IfReferenced {
        key: PciHostKey,
        provider: PciHostFactory,
        auto_mmio_extension: Range<u64>,
    },
}

#[cfg(target_arch = "aarch64")]
type PciHostFactory = Box<dyn FnOnce(&[DevicePlanRequest]) -> DeviceManagerResult<PciHostProvider>>;

impl VmDevicePlan {
    #[cfg(any(target_arch = "riscv64", test))]
    pub(crate) fn with_pools_for_vm(
        config: &AxVMConfig,
        nodes: Vec<DeviceNodeSpec>,
        replacement_ranges: &[Range<u64>],
        mut pools: ResourcePools,
    ) -> AxVmResult<Self> {
        Self::build(config, nodes, replacement_ranges, &mut pools, None)
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
    pub(crate) fn with_pci_host_for_vm(
        config: &AxVMConfig,
        nodes: Vec<DeviceNodeSpec>,
        replacement_ranges: &[Range<u64>],
        mut pools: ResourcePools,
        pci_host: PciHostProvider,
    ) -> AxVmResult<Self> {
        Self::build(
            config,
            nodes,
            replacement_ranges,
            &mut pools,
            Some(PciHostRegistration::Required(pci_host)),
        )
    }

    #[cfg(all(target_arch = "aarch64", test))]
    pub(crate) fn with_optional_pci_host_for_vm(
        config: &AxVMConfig,
        nodes: Vec<DeviceNodeSpec>,
        replacement_ranges: &[Range<u64>],
        mut pools: ResourcePools,
        pci_host: PciHostProvider,
        pci_auto_mmio_extension: Range<u64>,
    ) -> AxVmResult<Self> {
        let key = pci_host.key().clone();
        Self::build(
            config,
            nodes,
            replacement_ranges,
            &mut pools,
            Some(PciHostRegistration::IfReferenced {
                key,
                provider: Box::new(move |_| Ok(pci_host)),
                auto_mmio_extension: pci_auto_mmio_extension,
            }),
        )
    }

    /// Plans an optional PCI host whose aperture may depend on the final typed
    /// endpoint requirements.
    ///
    /// The factory runs only after endpoint models declare their BARs and the
    /// graph proves that at least one endpoint references the host key.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn with_sized_optional_pci_host_for_vm(
        config: &AxVMConfig,
        nodes: Vec<DeviceNodeSpec>,
        replacement_ranges: &[Range<u64>],
        mut pools: ResourcePools,
        host_key: PciHostKey,
        pci_host: impl FnOnce(&[DevicePlanRequest]) -> DeviceManagerResult<PciHostProvider> + 'static,
        pci_auto_mmio_extension: Range<u64>,
    ) -> AxVmResult<Self> {
        Self::build(
            config,
            nodes,
            replacement_ranges,
            &mut pools,
            Some(PciHostRegistration::IfReferenced {
                key: host_key,
                provider: Box::new(pci_host),
                auto_mmio_extension: pci_auto_mmio_extension,
            }),
        )
    }

    fn build(
        config: &AxVMConfig,
        nodes: Vec<DeviceNodeSpec>,
        replacement_ranges: &[Range<u64>],
        pools: &mut ResourcePools,
        pci_host: Option<PciHostRegistration>,
    ) -> AxVmResult<Self> {
        let mut builder = DeviceGraphBuilder::new();
        for node in nodes {
            builder.add(node).map_err(DeviceManagerError::from)?;
        }
        let configured_requests = match pci_host {
            #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
            Some(PciHostRegistration::Required(provider)) => {
                builder
                    .register_pci_host(provider)
                    .map_err(DeviceManagerError::from)?;
                builder.requests().map_err(DeviceManagerError::from)?
            }
            #[cfg(target_arch = "aarch64")]
            Some(PciHostRegistration::IfReferenced {
                key,
                provider,
                auto_mmio_extension,
            }) => {
                let requests = builder.requests().map_err(DeviceManagerError::from)?;
                if pci_host_is_referenced(&requests, &key) {
                    let provider = provider(&requests)?;
                    pools.add_auto_mmio_for_owner(provider.node_id(), auto_mmio_extension)?;
                    builder
                        .register_pci_host(provider)
                        .map_err(DeviceManagerError::from)?;
                    builder.requests().map_err(DeviceManagerError::from)?
                } else {
                    requests
                }
            }
            None => builder.requests().map_err(DeviceManagerError::from)?,
        };
        let fixed_internal_ranges = pools::fixed_mmio_ranges(&configured_requests)?;
        pools::reserve_guest_memory(config, pools)?;

        let mut replacement_ranges = replacement_ranges.to_vec();
        replacement_ranges.extend(fixed_internal_ranges);
        passthrough::add_host_nodes(config, &replacement_ranges, &mut builder)?;

        let declared = builder.declare().map_err(DeviceManagerError::from)?;
        let requests = declared.requests()?;
        pools::allow_fixed_requirements(&requests, pools)?;
        let graph = declared.resolve(core::mem::take(pools))?;
        Ok(Self { graph })
    }

    #[cfg(test)]
    pub(crate) fn has_host_passthrough(&self) -> bool {
        // Forwarded I/O ports can control a physical device without adding
        // a stage-2 mapping. An explicit host mapping also grants access.
        self.graph.nodes().any(|node| {
            node.kind() == DeviceNodeKind::HostPassthrough || node.host_mapping().is_some()
        })
    }

    pub(crate) const fn graph(&self) -> &ResolvedDeviceGraph {
        &self.graph
    }
}

#[cfg(target_arch = "aarch64")]
fn pci_host_is_referenced(requests: &[DevicePlanRequest], host: &PciHostKey) -> bool {
    requests.iter().any(|request| {
        request
            .requirements()
            .pci_function()
            .is_some_and(|function| function.host() == host)
    })
}

/// Small common capability exposed by every architecture-specific VM plan.
pub(crate) trait ArchitectureVmPlan {
    fn devices(&self) -> &VmDevicePlan;
}

/// Plan used by architectures with no extra immutable controller metadata.
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
pub(crate) struct SimpleVmPlan(VmDevicePlan);

#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
impl SimpleVmPlan {
    pub(crate) const fn new(devices: VmDevicePlan) -> Self {
        Self(devices)
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
impl ArchitectureVmPlan for SimpleVmPlan {
    fn devices(&self) -> &VmDevicePlan {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        AxVmError,
        config::{AxVMConfigParams, PhysCpuList},
    };

    struct FixedMmioInsideRamModel;

    impl DeviceModel for FixedMmioInsideRamModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            DeviceRequirements::new().with_mmio(
                ResourceSlot::new("registers")?,
                0x1000,
                0x1000,
                ResourceRequest::Fixed(0x8000_0000),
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

    #[test]
    fn fixed_mmio_inside_guest_memory_is_rejected() {
        let config = AxVMConfig::new(AxVMConfigParams {
            id: 1,
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            memory_regions: vec![axvm_types::GuestRamRequest::fixed(0x8000_0000, 0x2000).unwrap()],
            ..Default::default()
        });
        let nodes = vec![DeviceNodeSpec::virtual_device(
            DeviceNodeId::new("bad-mmio").unwrap(),
            Arc::new(FixedMmioInsideRamModel),
        )];

        let error = VmDevicePlan::with_pools_for_vm(&config, nodes, &[], ResourcePools::new())
            .err()
            .expect("fixed device MMIO inside guest RAM must conflict");

        let AxVmError::Device { operation, detail } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(operation, "manage virtual devices");
        assert!(detail.contains("mmio resource 0x80000000..0x80001000"));
        assert!(detail.contains("requested by bad-mmio"));
        assert!(detail.contains("existing owner guest-memory-0"));
        assert!(detail.contains("address ranges overlap"));
    }
}
