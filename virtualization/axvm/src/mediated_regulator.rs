//! Mediated two-level voltage-domain projection for guests.
//!
//! Guest kernels that lack the SCMI regulator driver can still drive a host
//! owned regulator through the standard `regulator-gpio` binding backed by a
//! one-register memory-mapped GPIO controller. The guest only observes the
//! projected two-level regulator; every state change is validated here and
//! forwarded to the platform's typed [`VoltageDomainProxy`].

#[cfg(any(target_arch = "aarch64", test))]
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(any(target_arch = "aarch64", test))]
use std::{format, sync::Arc};

#[cfg(any(target_arch = "aarch64", test))]
use axdevice_base::{DeviceAccess, DeviceContext, DeviceError, Resource};
#[cfg(any(target_arch = "aarch64", test))]
use rdif_cpufreq::native::{NativeVoltageDomainResource, ScmiProxyError, VoltageDomainProxy};

/// Base guest-physical address of the first mediated regulator GPIO window.
///
/// This lies at the start of the AArch64 virtual-device MMIO pool, outside the
/// guest RAM windows. Each mediated domain gets one 4 KiB page reserved as a
/// fixed device requirement, so the resource planner rejects any collision with
/// guest memory or another device.
pub(crate) const MEDIATED_REGULATOR_GPIO_MMIO_BASE: u64 = 0x0b00_0000;
/// Stride reserved for one mediated regulator GPIO controller.
pub(crate) const MEDIATED_REGULATOR_GPIO_WINDOW: u64 = 0x1000;
/// Size of the single `wd,mbl-gpio` data register.
pub(crate) const MEDIATED_REGULATOR_GPIO_SIZE: u64 = 4;

/// Returns the fixed MMIO base for guest-visible mediated domain `index`.
pub(crate) fn mediated_regulator_gpio_base(index: usize) -> u64 {
    MEDIATED_REGULATOR_GPIO_MMIO_BASE
        .saturating_add((index as u64).saturating_mul(MEDIATED_REGULATOR_GPIO_WINDOW))
}

/// Device model exposing one mediated voltage domain as a `regulator-gpio`
/// control register.
#[cfg(target_arch = "aarch64")]
pub(crate) struct MediatedGpioRegulatorModel {
    domain: NativeVoltageDomainResource,
    proxy: Arc<dyn VoltageDomainProxy>,
    base: u64,
}

#[cfg(target_arch = "aarch64")]
impl MediatedGpioRegulatorModel {
    pub(crate) fn new(
        domain: NativeVoltageDomainResource,
        proxy: Arc<dyn VoltageDomainProxy>,
        base: u64,
    ) -> Self {
        Self {
            domain,
            proxy,
            base,
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn model_error(
    operation: &'static str,
    detail: std::string::String,
) -> axdevice::DeviceManagerError {
    axdevice::DeviceManagerError::InvalidState { operation, detail }
}

#[cfg(target_arch = "aarch64")]
impl axdevice::DeviceModel for MediatedGpioRegulatorModel {
    fn requirements(&self) -> axdevice::DeviceManagerResult<axdevice::DeviceRequirements> {
        let slot = axdevice::ResourceSlot::new("registers")?;
        axdevice::DeviceRequirements::new().with_mmio(
            slot,
            MEDIATED_REGULATOR_GPIO_SIZE,
            4,
            axdevice::ResourceRequest::Fixed(self.base),
        )
    }

    fn firmware(&self) -> axdevice::DeviceFirmwareSpec {
        // The concrete GPIO and regulator-gpio nodes are projected into the
        // guest firmware after protected-provider validation.
        axdevice::DeviceFirmwareSpec::None
    }

    fn build(
        &self,
        context: &mut axdevice::DeviceBuildContext<'_>,
    ) -> axdevice::DeviceManagerResult<axdevice::DeviceBundle> {
        let slot = axdevice::ResourceSlot::new("registers")?;
        let (base, size) = context.mmio(&slot)?;
        if base != self.base || size != MEDIATED_REGULATOR_GPIO_SIZE {
            return Err(axdevice::DeviceManagerError::InvalidConfig {
                operation: "build mediated voltage-domain GPIO",
                detail: format!(
                    "planned range {base:#x}+{size:#x} differs from mediated window {:#x}+{:#x}",
                    self.base, MEDIATED_REGULATOR_GPIO_SIZE
                ),
            });
        }
        self.proxy
            .restore_default(self.domain.domain_id)
            .map_err(|error| {
                model_error(
                    "initialize mediated voltage-domain GPIO",
                    format!(
                        "host could not confirm default voltage for domain {}: {error}",
                        self.domain.domain_id
                    ),
                )
            })?;
        let device = Arc::new(MediatedGpioRegulatorDevice::new(
            self.domain.clone(),
            self.proxy.clone(),
            base,
            1,
        ));
        let mut bundle = axdevice::DeviceBundle::new();
        bundle.add_device(device);
        Ok(bundle)
    }
}

#[cfg(any(target_arch = "aarch64", test))]
struct MediatedGpioRegulatorDevice {
    domain: NativeVoltageDomainResource,
    proxy: Arc<dyn VoltageDomainProxy>,
    base: u64,
    state: AtomicU8,
    default_state: u8,
    modified: AtomicBool,
    resources: Box<[Resource]>,
}

#[cfg(any(target_arch = "aarch64", test))]
impl MediatedGpioRegulatorDevice {
    fn new(
        domain: NativeVoltageDomainResource,
        proxy: Arc<dyn VoltageDomainProxy>,
        base: u64,
        default_state: u8,
    ) -> Self {
        Self {
            domain,
            proxy,
            base,
            state: AtomicU8::new(default_state),
            default_state,
            modified: AtomicBool::new(false),
            resources: std::vec![Resource::MmioRange {
                base,
                size: MEDIATED_REGULATOR_GPIO_SIZE,
            }]
            .into_boxed_slice(),
        }
    }

    fn checked_offset(&self, access: &DeviceAccess) -> Result<usize, DeviceError> {
        if access.width().size() != MEDIATED_REGULATOR_GPIO_SIZE as usize {
            return Err(DeviceError::InvalidWidth {
                expected: axdevice_base::AccessWidth::Dword,
                actual: access.width(),
            });
        }
        let offset = access
            .address()
            .checked_sub(self.base)
            .ok_or(DeviceError::AccessDenied {
                operation: "access mediated voltage-domain GPIO",
                detail: format!("access {:#x} is outside mediated window", access.address()),
            })?;
        if offset != 0 {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        Ok(offset as usize)
    }

    fn voltage_for_state(&self, state: u8) -> Result<u32, DeviceError> {
        self.domain
            .levels_uv
            .get(state as usize)
            .copied()
            .ok_or(DeviceError::InvalidInput {
                operation: "select mediated voltage level",
                detail: format!("state {state} is not a supported voltage selector"),
            })
    }
}

#[cfg(any(target_arch = "aarch64", test))]
impl Drop for MediatedGpioRegulatorDevice {
    fn drop(&mut self) {
        if !self.modified.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = self.proxy.restore_default(self.domain.domain_id) {
            log::warn!(
                "mediated voltage domain {} restore failed on device release: {error}",
                self.domain.domain_id
            );
        }
    }
}

#[cfg(any(target_arch = "aarch64", test))]
impl axdevice_base::Device for MediatedGpioRegulatorDevice {
    fn name(&self) -> &str {
        "mediated-voltage-domain-gpio"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        self.checked_offset(access)?;
        Ok(u64::from(self.state.load(Ordering::Acquire)))
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        _context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        self.checked_offset(access)?;
        if value > 1 {
            return Err(DeviceError::InvalidInput {
                operation: "write mediated voltage-domain GPIO",
                detail: format!("unsupported GPIO state value {value:#x}"),
            });
        }
        let state = value as u8;
        let current = self.state.load(Ordering::Acquire);
        if state == current {
            return Ok(());
        }
        let target_uv = self.voltage_for_state(state)?;
        let confirmed = self
            .proxy
            .set_voltage(self.domain.domain_id, target_uv)
            .map_err(|error: ScmiProxyError| DeviceError::InvalidState {
                operation: "set mediated voltage-domain GPIO",
                detail: format!(
                    "host rejected domain {} voltage {target_uv} uV: {error}",
                    self.domain.domain_id
                ),
            })?;
        if confirmed != target_uv {
            return Err(DeviceError::InvalidState {
                operation: "confirm mediated voltage-domain GPIO",
                detail: format!(
                    "host confirmed {confirmed} uV instead of requested {target_uv} uV for domain \
                     {}",
                    self.domain.domain_id
                ),
            });
        }
        self.state.store(state, Ordering::Release);
        self.modified
            .store(state != self.default_state, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axdevice_base::{AccessWidth, BusKind, Device, DeviceVcpuId};

    use super::*;

    struct FakeVoltageProxy {
        calls: AtomicUsize,
        restore_calls: AtomicUsize,
        fail_next: AtomicBool,
    }

    impl FakeVoltageProxy {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                restore_calls: AtomicUsize::new(0),
                fail_next: AtomicBool::new(false),
            })
        }
    }

    impl VoltageDomainProxy for FakeVoltageProxy {
        fn voltage(&self, domain_id: u32) -> Result<u32, ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            Ok(3_300_000)
        }

        fn set_voltage(&self, domain_id: u32, microvolt: u32) -> Result<u32, ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(ScmiProxyError::Firmware("injected failure".into()));
            }
            Ok(microvolt)
        }

        fn restore_default(&self, domain_id: u32) -> Result<(), ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            self.restore_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn domain() -> NativeVoltageDomainResource {
        NativeVoltageDomainResource {
            domain_id: 0,
            name: "vccio_sd_s0".into(),
            provider_phandle: 0x44,
            provider_path: "/pmic".into(),
            levels_uv: std::vec![1_800_000, 3_300_000],
        }
    }

    fn access(base: u64) -> DeviceAccess {
        DeviceAccess::new(
            DeviceVcpuId::new(0),
            BusKind::Mmio,
            base,
            AccessWidth::Dword,
        )
    }

    struct NullContext;

    impl DeviceContext for NullContext {
        fn device_id(&self) -> axdevice_base::DeviceId {
            axdevice_base::DeviceId::new(0)
        }
    }

    #[test]
    fn gpio_writes_are_validated_and_restored_on_drop() {
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = MediatedGpioRegulatorDevice::new(domain(), proxy.clone(), base, 1);
        let mut context = NullContext;
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 1);
        device.write(&access(base), 0, &mut context).unwrap();
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 1);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 0);
        assert!(matches!(
            device.write(&access(base), 2, &mut context),
            Err(DeviceError::InvalidInput { .. })
        ));
        let wrong_width =
            DeviceAccess::new(DeviceVcpuId::new(0), BusKind::Mmio, base, AccessWidth::Word);
        assert!(matches!(
            device.read(&wrong_width, &mut context),
            Err(DeviceError::InvalidWidth { .. })
        ));
        drop(device);
        assert_eq!(proxy.restore_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn gpio_write_failure_keeps_previous_state() {
        let proxy = FakeVoltageProxy::new();
        proxy.fail_next.store(true, Ordering::SeqCst);
        let base = mediated_regulator_gpio_base(1);
        let device = MediatedGpioRegulatorDevice::new(domain(), proxy.clone(), base, 1);
        let mut context = NullContext;
        assert!(device.write(&access(base), 0, &mut context).is_err());
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 1);
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 1);
    }
}
