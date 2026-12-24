//! Owned AArch64 firmware-call routing for non-PSCI SMCs.
//!
//! The trap layer never forwards an SMC to EL3. It returns an owned exit and
//! this task-context router obtains the run's sealed `FirmwareCallPort`
//! service. Host SCMI transactions use the bounded private-shmem proxy;
//! explicitly delegated native owners forward only their exact manifest
//! doorbell while the matching host-wide generation lease is live.

use std::{format, sync::Arc, vec::Vec};

use axdevice::{ServiceCardinality, ServiceKey};
use axdevice_base::DeviceError;

use super::policy::smc_call;
use crate::{
    guest_firmware::{
        FirmwareCallOutcome, FirmwareCallPort, ScmiGuestState, smccc_query, valid_native_smc_args,
    },
    native_power::{owns_firmware_channel, owns_native_power_generation},
    services::RunServices,
};

pub(crate) struct FirmwareCallServiceKey;

impl ServiceKey for FirmwareCallServiceKey {
    type Service = dyn FirmwareCallPort;
    const NAME: &'static str = "aarch64-firmware-call";
    const CARDINALITY: ServiceCardinality = ServiceCardinality::Single;
}

#[derive(Debug)]
pub(crate) struct FirmwareCallExit {
    pub(crate) function_id: u64,
    pub(crate) args: [u64; 8],
    /// Host-assigned SCMI SMC doorbell for this VM, used only by builds that
    /// do not compile the protected SCMI mediation path.
    pub(crate) assigned_scmi_smc: Option<u32>,
}

/// Result of the legacy whitelist check used by builds without the protected
/// SCMI mediation capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LegacySmcRoute {
    /// Forward this exact assigned SCMI doorbell with zero arguments.
    Forward(u64),
    /// Every other SMC stays inside AxVisor as `SMCCC_RET_NOT_SUPPORTED`.
    NotSupported,
}

fn legacy_smc_route(function_id: u64, assigned_scmi_smc: Option<u32>) -> LegacySmcRoute {
    if function_id <= u64::from(u32::MAX)
        && assigned_scmi_smc.is_some_and(|assigned| function_id == u64::from(assigned))
    {
        LegacySmcRoute::Forward(function_id)
    } else {
        LegacySmcRoute::NotSupported
    }
}

pub(crate) fn handle(
    services: &RunServices,
    vcpu_id: usize,
    exit: FirmwareCallExit,
) -> crate::AxVmResult<[u64; 4]> {
    let function_id = exit.function_id;
    if let Some(values) = smccc_query(function_id, exit.args) {
        return Ok(values);
    }
    if !rdif_cpufreq::native::native_power_protection_compiled() {
        // Builds that do not compile the protected SCMI mediation path keep the
        // baseline whitelist required by existing boards (for example RK3568
        // and Phytium Pi SCMI clock consumers): architectural PSCI/SMCCC
        // queries stay virtual above, only the host-assigned SCMI doorbell is
        // forwarded with zero arguments, and every other SMC returns
        // SMCCC_RET_NOT_SUPPORTED. Vendor SIP calls and unassigned doorbells
        // must not gain access to EL3. Builds that compile native power
        // protection always use the owned route below.
        let LegacySmcRoute::Forward(function_id) =
            legacy_smc_route(function_id, exit.assigned_scmi_smc)
        else {
            return Ok(FirmwareCallOutcome::NotSupported.into_registers());
        };
        // SAFETY: the guest runs on this CPU, the call is the exact assigned
        // SCMI doorbell from lower EL with zero arguments, and this
        // compatibility path is compiled only when no native power protection
        // capability exists in the image.
        let result = unsafe { smc_call(function_id, 0, 0, 0) };
        return Ok([result.0, result.1, result.2, result.3]);
    }

    let Ok(port) = services
        .devices()
        .services()
        .require::<FirmwareCallServiceKey>()
    else {
        return Ok(FirmwareCallOutcome::NotSupported.into_registers());
    };
    Ok(port
        .call(services.run_id(), vcpu_id, function_id, exit.args)
        .into_registers())
}

/// Exact native firmware channel route held by the exclusive owner's run.
pub(crate) struct NativeFirmwarePort {
    channel: rdif_cpufreq::native::NativeFirmwareChannel,
}

impl NativeFirmwarePort {
    pub(crate) const fn new(channel: rdif_cpufreq::native::NativeFirmwareChannel) -> Self {
        Self { channel }
    }
}

impl FirmwareCallPort for NativeFirmwarePort {
    fn call(
        &self,
        run: crate::RunId,
        _vcpu_id: usize,
        function_id: u64,
        args: [u64; 8],
    ) -> FirmwareCallOutcome {
        if function_id != self.channel.function_id {
            return FirmwareCallOutcome::NotSupported;
        }
        let key = run.vm();
        if !owns_native_power_generation(key.vm_id(), key.generation())
            || !owns_firmware_channel(key.vm_id(), key.generation(), function_id)
        {
            return FirmwareCallOutcome::Denied;
        }
        if !valid_native_smc_args(&self.channel, function_id, args) {
            return FirmwareCallOutcome::Denied;
        }
        // SAFETY: the exact SMC doorbell belongs to the live generation-bound
        // native grant, the shared-memory argument is bounded to that channel,
        // and the guest is descheduled on this CPU. SCMI uses x0..x3.
        let result = unsafe { smc_call(function_id, args[1], args[2], args[3]) };
        FirmwareCallOutcome::Return([result.0, result.1, result.2, result.3])
    }
}

/// SCMI shared-memory window model used only when the host owns the firmware
/// channel. The guest sees a private emulated window at the firmware GPA; no
/// physical identity mapping covers the real shared memory.
pub(crate) struct ScmiGuestModel {
    channel: rdif_cpufreq::native::NativeFirmwareChannel,
    allowed_clock_ids: Vec<u32>,
    proxy: Arc<dyn rdif_cpufreq::native::ScmiProxy>,
    vm_id: usize,
}

impl ScmiGuestModel {
    pub(crate) fn new(
        channel: rdif_cpufreq::native::NativeFirmwareChannel,
        allowed_clock_ids: Vec<u32>,
        proxy: Arc<dyn rdif_cpufreq::native::ScmiProxy>,
        vm_id: usize,
    ) -> Self {
        Self {
            channel,
            allowed_clock_ids,
            proxy,
            vm_id,
        }
    }
}

impl axdevice::DeviceModel for ScmiGuestModel {
    fn requirements(&self) -> axdevice::DeviceManagerResult<axdevice::DeviceRequirements> {
        let slot = axdevice::ResourceSlot::new("scmi-shmem")?;
        axdevice::DeviceRequirements::new().with_mmio(
            slot,
            self.channel.shmem.length,
            1,
            axdevice::ResourceRequest::Fixed(self.channel.shmem.base),
        )
    }

    fn firmware(&self) -> axdevice::DeviceFirmwareSpec {
        axdevice::DeviceFirmwareSpec::None
    }

    fn build(
        &self,
        context: &mut axdevice::DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<axdevice::DeviceBundle> {
        let slot = axdevice::ResourceSlot::new("scmi-shmem")?;
        let (base, length) = context.mmio(&slot)?;
        if base != self.channel.shmem.base || length != self.channel.shmem.length {
            return Err(axdevice::DeviceManagerError::InvalidConfig {
                operation: "build guest SCMI shared-memory window",
                detail: format!(
                    "planned range {base:#x}+{length:#x} differs from firmware channel {:#x}+{:#x}",
                    self.channel.shmem.base, self.channel.shmem.length
                ),
            });
        }
        let state = Arc::new(ScmiGuestState::new(
            self.vm_id,
            self.channel.clone(),
            self.proxy.clone(),
            self.allowed_clock_ids.clone(),
        ));
        let device = Arc::new(ScmiGuestShmemDevice {
            base: self.channel.shmem.base,
            length: self.channel.shmem.length,
            state: state.clone(),
            resources: vec![axdevice_base::Resource::MmioRange {
                base: self.channel.shmem.base,
                size: self.channel.shmem.length,
            }]
            .into_boxed_slice(),
        });
        let service: Arc<dyn FirmwareCallPort> = state;
        let mut bundle = axdevice::DeviceBundle::new();
        bundle.add_device(device);
        bundle.provide_service::<FirmwareCallServiceKey>(service)?;
        Ok(bundle)
    }
}

struct ScmiGuestShmemDevice {
    base: u64,
    length: u64,
    state: Arc<ScmiGuestState>,
    resources: Box<[axdevice_base::Resource]>,
}

impl axdevice_base::Device for ScmiGuestShmemDevice {
    fn name(&self) -> &str {
        "scmi-guest-shmem"
    }

    fn resources(&self) -> &[axdevice_base::Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &axdevice_base::DeviceAccess,
        _context: &mut dyn axdevice_base::DeviceContext,
    ) -> Result<u64, DeviceError> {
        let offset = self.checked_offset(access)?;
        self.state.read(offset, access.width().size())
    }

    fn write(
        &self,
        access: &axdevice_base::DeviceAccess,
        value: u64,
        _context: &mut dyn axdevice_base::DeviceContext,
    ) -> Result<(), DeviceError> {
        let offset = self.checked_offset(access)?;
        self.state.write(offset, access.width().size(), value)
    }
}

impl ScmiGuestShmemDevice {
    fn checked_offset(&self, access: &axdevice_base::DeviceAccess) -> Result<usize, DeviceError> {
        if access.bus() != axdevice_base::BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let offset = access
            .address()
            .checked_sub(self.base)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })?;
        let width = access.width().size();
        if offset + width > self.length as usize || offset % width != 0 {
            return Err(DeviceError::InvalidInput {
                operation: "access guest SCMI shared memory",
                detail: format!("invalid access at window offset {offset:#x} width {width}"),
            });
        }
        Ok(offset)
    }
}

/// Native owner service-only model: installs the exact-channel firmware port
/// without creating any additional MMIO device.
pub(crate) struct NativeFirmwarePortModel {
    channel: rdif_cpufreq::native::NativeFirmwareChannel,
}

impl NativeFirmwarePortModel {
    pub(crate) const fn new(channel: rdif_cpufreq::native::NativeFirmwareChannel) -> Self {
        Self { channel }
    }
}

impl axdevice::DeviceModel for NativeFirmwarePortModel {
    fn requirements(&self) -> axdevice::DeviceManagerResult<axdevice::DeviceRequirements> {
        Ok(axdevice::DeviceRequirements::new())
    }

    fn firmware(&self) -> axdevice::DeviceFirmwareSpec {
        axdevice::DeviceFirmwareSpec::None
    }

    fn build(
        &self,
        _context: &mut axdevice::DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<axdevice::DeviceBundle> {
        let service: Arc<dyn FirmwareCallPort> =
            Arc::new(NativeFirmwarePort::new(self.channel.clone()));
        let mut bundle = axdevice::DeviceBundle::new();
        bundle.provide_service::<FirmwareCallServiceKey>(service)?;
        Ok(bundle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSIGNED_SCMI: u32 = 0x8200_0010;

    #[test]
    fn legacy_route_forwards_only_the_assigned_scmi_doorbell() {
        assert_eq!(
            legacy_smc_route(u64::from(ASSIGNED_SCMI), Some(ASSIGNED_SCMI)),
            LegacySmcRoute::Forward(0x8200_0010)
        );
        for rejected in [
            0x8200_0008, // Rockchip SIP_DRAM_CONFIG
            0x8200_0009, // Rockchip SIP_SHARE_MEM
            0x8200_000a, // Rockchip SIP_SIP_VERSION
            0x8200_0011,
            0x8000_0001,
            0x8000_0002,
            0xc400_0001,
        ] {
            assert_eq!(
                legacy_smc_route(rejected, Some(ASSIGNED_SCMI)),
                LegacySmcRoute::NotSupported,
                "SMC {rejected:#x} must not reach EL3"
            );
        }
        assert_eq!(
            legacy_smc_route(u64::from(ASSIGNED_SCMI), None),
            LegacySmcRoute::NotSupported
        );
        assert_eq!(
            legacy_smc_route(0x1_0000_0010, Some(ASSIGNED_SCMI)),
            LegacySmcRoute::NotSupported
        );
    }

    #[test]
    fn legacy_route_never_forwards_smccc_read_only_queries() {
        for function_id in [
            crate::guest_firmware::SMCCC_VERSION_FUNCTION,
            crate::guest_firmware::SMCCC_ARCH_FEATURES_FUNCTION,
            crate::guest_firmware::SMCCC_ARCH_SOC_ID_FUNCTION,
        ] {
            assert!(
                smccc_query(function_id, [function_id; 8]).is_some(),
                "SMCCC query {function_id:#x} is answered virtually"
            );
            assert_eq!(
                legacy_smc_route(function_id, Some(ASSIGNED_SCMI)),
                LegacySmcRoute::NotSupported
            );
        }
    }
}
