//! Per-VM host SCMI mediation and native firmware-route graph bootstrap.

use core::ops::Range;
use std::{sync::Arc, vec::Vec};

use axdevice::{DeviceNodeId, DeviceNodeSpec};
use axdevice_base::{Device, DeviceAccess, DeviceContext, DeviceError, Resource};

use super::firmware_call::{NativeFirmwarePortModel, ScmiGuestModel};
use crate::{
    AxVmError, AxVmResult,
    config::AxVMConfig,
    mediated_regulator::{MediatedGpioRegulatorModel, mediated_regulator_gpio_base},
};

pub(super) struct ScmiGuestBootstrap {
    nodes: Vec<DeviceNodeSpec>,
    replacement_ranges: Vec<Range<u64>>,
}

impl ScmiGuestBootstrap {
    pub(super) fn from_config(config: &AxVMConfig) -> AxVmResult<Self> {
        let mut nodes = Vec::new();
        let mut replacement_ranges = Vec::new();

        if let Some(grant) = config.native_power_grant() {
            // The authorized native owner receives its manifest channel and
            // physical provider mappings. Other VMs have their mutable ranges
            // punched out by the non-owner branch below.
            for channel in &grant.resources().firmware_channels {
                let id = DeviceNodeId::new(std::format!(
                    "native-firmware-port@{:x}",
                    channel.function_id
                ))?;
                nodes.push(DeviceNodeSpec::virtual_device(
                    id,
                    Arc::new(NativeFirmwarePortModel::new(channel.clone())),
                ));
            }
            return Ok(Self {
                nodes,
                replacement_ranges,
            });
        }

        let mut protected_ranges = Vec::new();
        if let Some(manifest) = rdif_cpufreq::native::native_power_resources() {
            manifest
                .validate_structure()
                .map_err(AxVmError::invalid_config)?;
            protected_ranges = manifest.mutable_mmio_ranges();
        }

        let mut mediated_shmem = None;
        if config.uses_passthrough_address_space()
            && let Some(proxy) = rdif_cpufreq::native::scmi_proxy()
        {
            let channel = proxy.channel();
            if channel.shmem.base != 0 {
                let range = checked_native_range(channel.shmem)?;
                let id =
                    DeviceNodeId::new(std::format!("guest-scmi-shmem@{:x}", channel.shmem.base))?;
                nodes.push(DeviceNodeSpec::host_replacement(
                    id,
                    Arc::new(ScmiGuestModel::new(
                        channel.clone(),
                        config.scmi_allowed_clock_ids().to_vec(),
                        proxy,
                        config.id(),
                    )),
                ));
                replacement_ranges.push(range);
                mediated_shmem = Some(channel.shmem);
            }
        }

        if !config.mediated_voltage_domains().is_empty() {
            if !config.uses_passthrough_address_space() {
                return Err(AxVmError::unsupported(
                    "mediate guest vqmmc supply",
                    "mediated voltage domains require a passthrough guest address space",
                ));
            }
            let proxy = rdif_cpufreq::native::voltage_domain_proxy().ok_or_else(|| {
                AxVmError::unsupported(
                    "mediate guest vqmmc supply",
                    "host voltage-domain proxy is unavailable",
                )
            })?;
            for (index, domain) in config.mediated_voltage_domains().iter().enumerate() {
                let id = DeviceNodeId::new(std::format!(
                    "mediated-voltage-domain-{}",
                    domain.domain_id
                ))?;
                nodes.push(DeviceNodeSpec::virtual_device(
                    id,
                    Arc::new(MediatedGpioRegulatorModel::new(
                        domain.clone(),
                        proxy.clone(),
                        mediated_regulator_gpio_base(index),
                        config.id(),
                    )),
                ));
            }
        }

        // Every mutable host-owned provider window must be a fixed graph claim
        // so the address-space planner removes it from the passthrough window
        // and explicit/virtual device requirements cannot overlap it. If the
        // shared-memory window was already claimed by the mediated SCMI model,
        // that model owns the fixed reservation instead.
        for range in protected_ranges {
            if mediated_shmem == Some(range) {
                continue;
            }
            let checked = checked_native_range(range)?;
            if replacement_ranges.contains(&checked) {
                continue;
            }
            let id = DeviceNodeId::new(std::format!("protected-native-power@{:x}", range.base))?;
            nodes.push(DeviceNodeSpec::host_replacement(
                id,
                Arc::new(ProtectedNativePowerModel {
                    base: range.base,
                    length: range.length,
                }),
            ));
            replacement_ranges.push(checked);
        }

        Ok(Self {
            nodes,
            replacement_ranges,
        })
    }

    pub(super) fn take_nodes(&mut self) -> Vec<DeviceNodeSpec> {
        std::mem::take(&mut self.nodes)
    }

    pub(super) fn take_replacement_ranges(&mut self) -> Vec<Range<u64>> {
        std::mem::take(&mut self.replacement_ranges)
    }
}

fn checked_native_range(range: rdif_cpufreq::native::NativeMmioRange) -> AxVmResult<Range<u64>> {
    let end = range
        .end()
        .filter(|_| range.length != 0)
        .ok_or_else(|| AxVmError::invalid_config("native power MMIO range is invalid"))?;
    Ok(range.base..end)
}

struct ProtectedNativePowerModel {
    base: u64,
    length: u64,
}

impl axdevice::DeviceModel for ProtectedNativePowerModel {
    fn requirements(&self) -> axdevice::DeviceManagerResult<axdevice::DeviceRequirements> {
        let slot = axdevice::ResourceSlot::new("protected-mmio")?;
        axdevice::DeviceRequirements::new().with_mmio(
            slot,
            self.length,
            1,
            axdevice::ResourceRequest::Fixed(self.base),
        )
    }

    fn firmware(&self) -> axdevice::DeviceFirmwareSpec {
        axdevice::DeviceFirmwareSpec::None
    }

    fn build(
        &self,
        context: &mut axdevice::DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<axdevice::DeviceBundle> {
        let slot = axdevice::ResourceSlot::new("protected-mmio")?;
        let (base, length) = context.mmio(&slot)?;
        if base != self.base || length != self.length {
            return Err(axdevice::DeviceManagerError::InvalidConfig {
                operation: "build protected native power MMIO reservation",
                detail: std::format!(
                    "planned range {base:#x}+{length:#x} differs from protected manifest range \
                     {:#x}+{:#x}",
                    self.base,
                    self.length
                ),
            });
        }
        let device = Arc::new(ProtectedNativePowerDevice {
            base,
            length,
            resources: vec![Resource::MmioRange { base, size: length }].into_boxed_slice(),
        });
        let mut bundle = axdevice::DeviceBundle::new();
        bundle.add_device(device);
        Ok(bundle)
    }
}

struct ProtectedNativePowerDevice {
    base: u64,
    length: u64,
    resources: Box<[Resource]>,
}

impl ProtectedNativePowerDevice {
    fn check_access(&self, access: &DeviceAccess) -> Result<(), DeviceError> {
        let offset = access
            .address()
            .checked_sub(self.base)
            .ok_or(DeviceError::AccessDenied {
                operation: "access protected host native power MMIO",
                detail: std::format!("access {:#x} is outside protected window", access.address()),
            })?;
        let width = access.width().size() as u64;
        if offset
            .checked_add(width)
            .is_none_or(|end| end > self.length)
        {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        Err(DeviceError::AccessDenied {
            operation: "access protected host native power MMIO",
            detail: std::format!(
                "guest access to host-owned range {:#x}+{:#x} is denied",
                self.base,
                self.length
            ),
        })
    }
}

impl Device for ProtectedNativePowerDevice {
    fn name(&self) -> &str {
        "protected-native-power-mmio"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        self.check_access(access)?;
        unreachable!("protected access always denied")
    }

    fn write(
        &self,
        access: &DeviceAccess,
        _value: u64,
        _context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        self.check_access(access)
    }
}

#[cfg(test)]
mod tests {
    use rdif_cpufreq::native::{
        NativeCpuResource, NativeDomainResource, NativeMmioRange, NativePowerResources,
        NativeProviderResource, install_host_policy, publish_native_power_resources,
        reset_host_state_for_test,
    };

    use super::*;
    use crate::native_power::test_serial_guard;

    #[test]
    fn mutable_manifest_ranges_are_protected_host_replacements() {
        let _guard = test_serial_guard();
        reset_host_state_for_test();
        install_host_policy(rdif_cpufreq::native::NativePowerOwner::DelegatedTo {
            builtin_vm_id: 9,
        })
        .unwrap();
        let range = NativeMmioRange::new(0xfd59_0000, 0x1000);
        publish_native_power_resources(NativePowerResources {
            domains: vec![NativeDomainResource {
                id: rdif_cpufreq::DomainId::new(0),
                hardware_cpu_ids: vec![0],
                opp_frequencies_hz: vec![1_000_000_000],
                provider_refs: vec![],
            }],
            cpus: vec![NativeCpuResource {
                hardware_id: 0,
                domain_index: 0,
                provider_refs: vec![],
                opp_frequencies_hz: vec![1_000_000_000],
            }],
            providers: vec![NativeProviderResource {
                phandle: 1,
                path: "/syscon@fd590000".into(),
                mutable: true,
                mmio: vec![range],
                specifiers: vec![vec![]],
                firmware_channel: None,
            }],
            ..Default::default()
        })
        .unwrap();
        let mut config = AxVMConfig::new(crate::config::AxVMConfigParams {
            id: 2,
            guest_profile: crate::config::GuestProfile::Passthrough,
            ..Default::default()
        });
        config.set_native_power_grant(None);
        let mut bootstrap = ScmiGuestBootstrap::from_config(&config).unwrap();
        let nodes = bootstrap.take_nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id().as_str(), "protected-native-power@fd590000");
        assert_eq!(
            bootstrap.take_replacement_ranges(),
            vec![0xfd59_0000..0xfd59_1000]
        );
        // The protected model claims the exact fixed window and rejects access.
        let model = ProtectedNativePowerModel {
            base: range.base,
            length: range.length,
        };
        let requirements = axdevice::DeviceModel::requirements(&model).unwrap();
        assert!(requirements.entries().iter().any(|requirement| {
            matches!(
                requirement,
                axdevice::DeviceRequirement::Mmio {
                    size,
                    request: axdevice::ResourceRequest::Fixed(base),
                    ..
                } if *base == range.base && *size == range.length
            )
        }));
        reset_host_state_for_test();
    }
}
