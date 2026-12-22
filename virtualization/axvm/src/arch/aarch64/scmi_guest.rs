//! Per-VM host SCMI mediation and native firmware-route graph bootstrap.

use core::ops::Range;
use std::{sync::Arc, vec::Vec};

use axdevice::{DeviceNodeId, DeviceNodeSpec};

use super::firmware_call::{NativeFirmwarePortModel, ScmiGuestModel};
use crate::{AxVmError, AxVmResult, config::AxVMConfig};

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

        if let Some(manifest) = rdif_cpufreq::native::native_power_resources() {
            manifest
                .validate_structure()
                .map_err(AxVmError::invalid_config)?;
            for range in manifest.mutable_mmio_ranges() {
                replacement_ranges.push(checked_native_range(range)?);
            }
        }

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
                        channel,
                        config.scmi_allowed_clock_ids().to_vec(),
                        proxy,
                        config.id(),
                    )),
                ));
                replacement_ranges.push(range);
            }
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
