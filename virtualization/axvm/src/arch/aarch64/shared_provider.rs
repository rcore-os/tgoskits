//! Mediation for physical MMIO providers shared with a passthrough guest.

use core::ops::Range;
use std::{format, sync::Arc, vec, vec::Vec};

use axdevice::*;
use axvm_types::AddressSpacePolicy;
use rdif_clk::{ClockMmioGrant, SharedWindowGrant};

use crate::{
    config::*,
    host::shared_mmio::{OwnerClockWindow, SharedMmioDevice},
    machine::*,
    *,
};

fn clock_references_for_plan(config: &AxVMConfig) -> Vec<GuestClockReference> {
    if config.address_space_policy() != AddressSpacePolicy::Passthrough {
        return Vec::new();
    }
    config
        .serial_firmware_identity()
        .and_then(GuestSerialFirmwareIdentity::fdt)
        .map(|identity| identity.clock_references.clone())
        .unwrap_or_default()
}

/// Immutable shared-provider mediation selected during AArch64 VM planning.
pub(super) struct SharedProviderBootstrap {
    plans: Arc<[SharedProviderPlan]>,
}

impl SharedProviderBootstrap {
    pub(super) fn from_config(config: &AxVMConfig) -> AxVmResult<Self> {
        let references = clock_references_for_plan(config);
        let plans = build_provider_plans(&references)?;
        Ok(Self {
            plans: plans.into(),
        })
    }

    pub(super) fn device_nodes(&self) -> AxVmResult<Vec<DeviceNodeSpec>> {
        let mut nodes = Vec::with_capacity(self.plans.len());
        for plan in self.plans.iter() {
            let name = format!("shared-clock-provider@{:x}", plan.region.base);
            nodes.push(DeviceNodeSpec::host_replacement(
                DeviceNodeId::new(name.clone())?,
                Arc::new(SharedProviderModel {
                    name,
                    region: plan.region,
                    grant: plan.grant.clone(),
                }),
            ));
        }
        Ok(nodes)
    }

    pub(super) fn replacement_ranges(&self) -> AxVmResult<Vec<Range<u64>>> {
        self.plans
            .iter()
            .map(|plan| checked_range(plan.region))
            .collect()
    }
}

fn build_provider_plans(references: &[GuestClockReference]) -> AxVmResult<Vec<SharedProviderPlan>> {
    let mut providers: Vec<(u32, Vec<&GuestClockReference>)> = Vec::new();
    for reference in references {
        match providers
            .iter_mut()
            .find(|(phandle, _)| *phandle == reference.provider_phandle)
        {
            Some((_, group)) => group.push(reference),
            None => providers.push((reference.provider_phandle, vec![reference])),
        }
    }

    let mut plans = Vec::new();
    for (provider_phandle, group) in providers {
        let Some(region) = provider_region(group[0])? else {
            continue;
        };
        for reference in &group {
            if provider_region(reference)? != Some(region) {
                return Err(AxVmError::invalid_config(format!(
                    "clock provider {provider_phandle:#x} resolved to inconsistent MMIO regions"
                )));
            }
        }

        let clock_ids = group
            .iter()
            .map(|reference| provider_clock_id(reference))
            .collect::<AxVmResult<Vec<_>>>()?;
        let Some(grant) = provider_window(provider_phandle, &clock_ids, region)? else {
            continue;
        };

        // The provider narrows its own window to the range the firmware
        // located; anything else would mean the description moved the window.
        if grant.base() != region.base || grant.length() != region.length {
            return Err(AxVmError::resource_unavailable(
                "clock provider window",
                format!(
                    "provider {provider_phandle:#x} narrowed {:#x}..+{:#x} instead of the located \
                     window {:#x}..+{:#x}",
                    grant.base(),
                    grant.length(),
                    region.base,
                    region.length
                ),
            ));
        }

        plans.push(SharedProviderPlan { region, grant });
    }
    Ok(plans)
}

fn provider_region(reference: &GuestClockReference) -> AxVmResult<Option<GuestMmioRegion>> {
    match reference.provider_regions.as_slice() {
        [] => Ok(None),
        [region] => Ok(Some(*region)),
        regions => Err(AxVmError::unsupported(
            "mediate shared clock provider",
            format!(
                "clock provider {:#x} exposes {} MMIO regions; exactly one is supported",
                reference.provider_phandle,
                regions.len()
            ),
        )),
    }
}

fn provider_clock_id(reference: &GuestClockReference) -> AxVmResult<rdif_clk::ClockId> {
    let [selector] = reference.specifier.as_slice() else {
        return Err(AxVmError::unsupported(
            "mediate shared clock provider",
            format!(
                "clock provider {:#x} uses {} selector cells; one is required",
                reference.provider_phandle,
                reference.specifier.len()
            ),
        ));
    };
    Ok(rdif_clk::ClockId::from(*selector as usize))
}

fn provider_window(
    provider_phandle: u32,
    clock_ids: &[rdif_clk::ClockId],
    region: GuestMmioRegion,
) -> AxVmResult<Option<ClockMmioGrant>> {
    let provider_id =
        rdrive::fdt_phandle_to_device_id(provider_phandle.into()).ok_or_else(|| {
            AxVmError::resource_unavailable(
                "clock provider",
                format!("FDT phandle {provider_phandle:#x} is not registered"),
            )
        })?;
    let provider = rdrive::get::<rdif_clk::Clk>(provider_id).map_err(|error| {
        AxVmError::resource_unavailable(
            "clock provider",
            format!("FDT phandle {provider_phandle:#x} has no rdif-clk capability: {error}"),
        )
    })?;
    let clock = provider.lock().map_err(|error| {
        AxVmError::resource_unavailable(
            "clock provider",
            format!("failed to lock FDT phandle {provider_phandle:#x}: {error}"),
        )
    })?;
    let requested_end = region.base.checked_add(region.length).ok_or_else(|| {
        AxVmError::resource_unavailable(
            "clock provider window",
            format!("clock provider {provider_phandle:#x} window overflows this host"),
        )
    })?;
    let requested = region.base..requested_end;

    // The borrow issues the window only; the returned grant holds the
    // provider's own access path, so no device guard outlives this call.
    match clock.assignment_mmio_window(clock_ids, requested) {
        Some(SharedWindowGrant::Granted(grant)) => Ok(Some(grant)),
        Some(SharedWindowGrant::Unmediated) => Ok(None),
        None => Err(AxVmError::unsupported(
            "mediate shared clock provider",
            format!(
                "provider {provider_phandle:#x} cannot mediate {:#x}..+{:#x} for clocks {:?}",
                region.base, region.length, clock_ids
            ),
        )),
    }
}

struct SharedProviderPlan {
    region: GuestMmioRegion,
    grant: ClockMmioGrant,
}

fn checked_range(region: GuestMmioRegion) -> AxVmResult<Range<u64>> {
    let base = region.base as u64;
    let length = region.length as u64;
    let end = base
        .checked_add(length)
        .filter(|_| length != 0)
        .ok_or_else(|| AxVmError::invalid_config("shared provider MMIO range is invalid"))?;
    Ok(base..end)
}

struct SharedProviderModel {
    name: std::string::String,
    region: GuestMmioRegion,
    grant: ClockMmioGrant,
}

impl DeviceModel for SharedProviderModel {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        DeviceRequirements::new().with_mmio(
            ResourceSlot::new("registers")?,
            self.region.length as u64,
            1,
            ResourceRequest::Fixed(self.region.base as u64),
        )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::None
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let (base, length) = context.mmio(&ResourceSlot::new("registers")?)?;
        if base != self.region.base as u64 || length != self.region.length as u64 {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build shared MMIO provider",
                detail: format!(
                    "planned range {base:#x}..+{length:#x} differs from provider {:#x}..+{:#x}",
                    self.region.base, self.region.length
                ),
            });
        }
        if self.grant.base() as u64 != base || self.grant.length() as u64 != length {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build shared MMIO provider",
                detail: format!(
                    "provider grant {:#x}..+{:#x} differs from planned range \
                     {base:#x}..+{length:#x}",
                    self.grant.base(),
                    self.grant.length()
                ),
            });
        }

        // The trap serves the firmware-described window, but every register
        // access goes through the clock provider's own window grant, so no
        // described address is mapped here.
        let device = Arc::new(SharedMmioDevice::new(
            self.name.clone(),
            self.region.base,
            self.region.length,
            Arc::new(OwnerClockWindow::new(self.grant.clone())),
        ));
        Ok(DeviceBundle::from_registration(DeviceRegistration::Device(
            device,
        )))
    }
}
