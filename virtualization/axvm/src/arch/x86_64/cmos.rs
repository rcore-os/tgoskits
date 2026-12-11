//! Device-graph factory for the x86 CMOS platform device.

use axdevice::*;

use crate::{AxVmResult, config::AxVMConfig};

pub(super) fn guest_low_memory_size(config: &AxVMConfig) -> AxVmResult<u64> {
    // Fixed placements commit exactly the configured GPA during RAM preparation,
    // so a region fixed at GPA 0 is the firmware low-memory size. Reserved and
    // identity regions are not low RAM, and identity is rejected for this target
    // before the plan runs.
    for region in config.memory_regions() {
        let range = region.allocated_fixed_range().map_err(|overflow| {
            crate::AxVmError::invalid_config(std::format!(
                "x86 guest RAM range overflows: {overflow}"
            ))
        })?;
        if let Some((0, end)) = range {
            return Ok(end);
        }
    }
    Err(crate::AxVmError::invalid_config(
        "x86 firmware requires guest RAM at GPA 0",
    ))
}

pub(super) struct X86CmosModel {
    low_memory_size: u64,
}

impl X86CmosModel {
    pub(super) const fn new(low_memory_size: u64) -> Self {
        Self { low_memory_size }
    }
}

impl DeviceModel for X86CmosModel {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        DeviceRequirements::new().with_pio(
            ResourceSlot::new("registers")?,
            2,
            1,
            ResourceRequest::Fixed(0x70),
        )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::interfaces(
            None,
            Some(std::vec![AcpiContributionSpec::Conventional(
                AcpiDeviceSpec::new("RTC0", "PNP0B00").with_register(
                    ResourceSlot::new("registers").expect("static CMOS slot is valid"),
                ),
            )]),
        )
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let range = context.pio(&ResourceSlot::new("registers")?)?;
        if range != (0x70, 2) {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build x86 CMOS",
                detail: "planned CMOS range must be 0x70..=0x71".into(),
            });
        }
        Ok(DeviceBundle::from_registration(DeviceRegistration::Device(
            std::sync::Arc::new(axdevice::X86CmosDevice::new(self.low_memory_size)),
        )))
    }
}
