//! Immutable AArch64 device, VGIC, and firmware construction plan.

use core::ops::Range;
use std::vec::Vec;

use axdevice::{DeviceFirmwareBinding, DeviceNodeId, DeviceNodeSpec};

use super::{firmware_plan::*, pci_plan::*, scmi_guest::*, shared_provider::*, vgic::*};
use crate::{config::*, machine::*, vm::prepare::device_plan::*, *};

/// Complete AArch64 plan created once before firmware and devices are finalized.
pub(crate) struct Aarch64VmPlan {
    devices: VmDevicePlan,
    firmware: Aarch64FirmwarePlan,
}

impl Aarch64VmPlan {
    pub(crate) fn new(config: &AxVMConfig) -> AxVmResult<Self> {
        let vgic = VgicConstructionPlan::new(config)?;
        let profile = config
            .gic_profile()
            .ok_or_else(|| AxVmError::invalid_config("AArch64 machine profile has no VGIC"))?;
        let controller_id = DeviceNodeId::new("vgic")?;
        let mut nodes = std::vec![
            DeviceNodeSpec::host_replacement(
                controller_id.clone(),
                super::vgic::model(config.id(), &vgic),
            )
            .with_firmware_binding(DeviceFirmwareBinding::FdtNode(profile.node_path.clone())),
        ];

        let shared_providers = SharedProviderBootstrap::from_config(config)?;
        nodes.extend(shared_providers.device_nodes()?);
        let mut scmi_guest = ScmiGuestBootstrap::from_config(config)?;
        nodes.extend(scmi_guest.take_nodes());
        let default_message_controller = match vgic.config() {
            arm_vgic::ArmVgicConfig::V3(config) => config
                .its()
                .first()
                .map(|its| (config.controller_id(), its.id())),
            arm_vgic::ArmVgicConfig::V2(_) => None,
        };
        crate::configured::append_configured_devices(
            config,
            &mut nodes,
            &controller_id,
            vgic.config().controller_id(),
            // PCI-backed configured models resolve their BARs against this
            // architecture's single generic-ECAM host.
            Some(host_key()),
            default_message_controller,
        )?;

        let mut replacement_ranges = gic_ranges(profile)?;
        replacement_ranges.extend(shared_providers.replacement_ranges()?);
        replacement_ranges.extend(scmi_guest.take_replacement_ranges());
        if config
            .serial_firmware_identity()
            .and_then(GuestSerialFirmwareIdentity::fdt)
            .is_some()
        {
            replacement_ranges.push(serial_range(config.serial_profile())?);
        }

        let pci_controller = controller_id.clone();
        let inherited_reserved = config
            .reserved_address_ranges()
            .iter()
            .map(|range| (range.base_gpa, range.length))
            .collect::<Vec<_>>();
        let devices = VmDevicePlan::with_sized_optional_pci_host_for_vm(
            config,
            nodes,
            &replacement_ranges,
            super::resource_pools::create(vgic.config())?,
            host_key(),
            move |requests| provider_for_requests(&pci_controller, requests, &inherited_reserved),
            super::resource_pools::PCI_AUTO_MMIO_SEARCH_EXTENSION.clone(),
        )?;
        let firmware = Aarch64FirmwarePlan::new(config, vgic.config(), devices.graph())?;
        Ok(Self { devices, firmware })
    }

    pub(crate) const fn gic_profile(&self) -> &GuestGicProfile {
        self.firmware.gic()
    }

    pub(crate) const fn serial_profile(&self) -> GuestSerialProfile {
        self.firmware.serial()
    }

    pub(crate) const fn serial_fdt_identity(&self) -> Option<&GuestSerialFdtIdentity> {
        self.firmware.serial_identity()
    }

    pub(crate) fn serial_devices(&self) -> &[ResolvedSerialDevice] {
        self.firmware.serials()
    }

    pub(crate) fn firmware_devices(&self) -> &[crate::boot::fdt::device::ResolvedFdtDevice] {
        self.firmware.devices()
    }

    pub(crate) const fn timer_profile(&self) -> &GuestTimerProfile {
        self.firmware.timer()
    }

    pub(crate) fn pci_firmware(&self) -> Option<crate::boot::fdt::core::pci::GuestPciHost> {
        self.firmware.pci()
    }
}

impl ArchitectureVmPlan for Aarch64VmPlan {
    fn devices(&self) -> &VmDevicePlan {
        &self.devices
    }
}

fn gic_ranges(profile: &GuestGicProfile) -> AxVmResult<Vec<Range<u64>>> {
    let mut ranges = std::vec![checked_range(profile.distributor, "GIC Distributor")?];
    match &profile.cpu_region {
        GuestGicCpuRegion::CpuInterface(region) => {
            ranges.push(checked_range(*region, "GIC CPU interface")?);
        }
        GuestGicCpuRegion::Redistributors(redistributors) => {
            for region in &redistributors.regions {
                ranges.push(checked_range(*region, "GIC Redistributor")?);
            }
        }
    }
    for its in &profile.its {
        ranges.push(checked_range(its.registers, "GIC ITS")?);
    }
    Ok(ranges)
}

fn serial_range(profile: GuestSerialProfile) -> AxVmResult<Range<u64>> {
    match profile.transport {
        GuestSerialTransport::Mmio { base, length, .. } => {
            checked_range(GuestMmioRegion { base, length }, "serial")
        }
        GuestSerialTransport::Port { .. } => Err(AxVmError::invalid_config(
            "AArch64 serial replacement must use MMIO",
        )),
    }
}

fn checked_range(region: GuestMmioRegion, owner: &'static str) -> AxVmResult<Range<u64>> {
    let base = region.base as u64;
    let length = region.length as u64;
    let end = base
        .checked_add(length)
        .filter(|_| length != 0)
        .ok_or_else(|| AxVmError::invalid_config(std::format!("{owner} range is invalid")))?;
    Ok(base..end)
}
