//! Mediated two-level voltage-domain projection for guests.
//!
//! Guest kernels that lack the SCMI regulator driver can still drive a host
//! owned regulator through the standard `regulator-gpio` binding backed by a
//! one-register memory-mapped GPIO controller. The guest only observes the
//! projected two-level regulator; every state change is validated here and
//! forwarded to the platform's typed [`VoltageDomainProxy`].

#[cfg(any(target_arch = "aarch64", test))]
use std::{
    format,
    sync::{Arc, Mutex},
};

#[cfg(any(target_arch = "aarch64", test))]
use axdevice::{DeviceManagerError, DeviceManagerResult};
#[cfg(any(target_arch = "aarch64", test))]
use axdevice_base::{DeviceAccess, DeviceContext, DeviceError, Resource};
#[cfg(any(target_arch = "aarch64", test))]
use rdif_cpufreq::native::{
    NativePowerError, NativeVoltageDomainResource, ScmiProxyError, VoltageDomainClaim,
    VoltageDomainProxy, claim_voltage_domain,
};

#[cfg(any(target_arch = "aarch64", test))]
use crate::sync::MutexExt;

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
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) struct MediatedGpioRegulatorModel {
    domain: NativeVoltageDomainResource,
    proxy: Arc<dyn VoltageDomainProxy>,
    base: u64,
    owner_vm: usize,
}

#[cfg(any(target_arch = "aarch64", test))]
impl MediatedGpioRegulatorModel {
    pub(crate) fn new(
        domain: NativeVoltageDomainResource,
        proxy: Arc<dyn VoltageDomainProxy>,
        base: u64,
        owner_vm: usize,
    ) -> Self {
        Self {
            domain,
            proxy,
            base,
            owner_vm,
        }
    }
}

#[cfg(any(target_arch = "aarch64", test))]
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
            return Err(DeviceManagerError::InvalidConfig {
                operation: "build mediated voltage-domain GPIO",
                detail: format!(
                    "planned range {base:#x}+{size:#x} differs from mediated window {:#x}+{:#x}",
                    self.base, MEDIATED_REGULATOR_GPIO_SIZE
                ),
            });
        }
        let claim = claim_voltage_domain(self.owner_vm, self.domain.domain_id, self.proxy.clone())
            .map_err(|error| DeviceManagerError::ResourceConflict {
                operation: "claim mediated voltage domain",
                detail: format!(
                    "VM {} could not claim host voltage domain {}: {error}",
                    self.owner_vm, self.domain.domain_id
                ),
            })?;
        claim
            .mark_touched()
            .map_err(|error| DeviceManagerError::InvalidState {
                operation: "mark mediated voltage-domain GPIO touched",
                detail: format!(
                    "VM {} could not mark host voltage domain {} touched: {error}",
                    self.owner_vm, self.domain.domain_id
                ),
            })?;
        let device = Arc::new(MediatedGpioRegulatorDevice::new(
            self.domain.clone(),
            self.proxy.clone(),
            base,
            1,
            claim,
        ));
        if let Err(error) = device.initialize() {
            if let Err(settle_error) = device.settle_failed_initialize() {
                return Err(DeviceManagerError::InvalidState {
                    operation: "settle failed mediated voltage-domain initialization",
                    detail: format!("{error}; could not settle domain claim: {settle_error}"),
                });
            }
            return Err(error);
        }
        let mut bundle = axdevice::DeviceBundle::new();
        bundle.add_device(device.clone());
        let lifecycle: Arc<dyn axdevice::DeviceLifecycle> = device;
        bundle.add_lifecycle(lifecycle);
        Ok(bundle)
    }
}

#[cfg(any(target_arch = "aarch64", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VerifiedVoltage {
    Confirmed(u8),
    Unknown,
}

#[cfg(any(target_arch = "aarch64", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RegulatorLifecycleState {
    Running,
    Suspended,
    Stopped,
}

#[cfg(any(target_arch = "aarch64", test))]
struct MediatedRegulatorState {
    voltage: VerifiedVoltage,
    lifecycle: RegulatorLifecycleState,
    claim: Option<VoltageDomainClaim>,
}

#[cfg(any(target_arch = "aarch64", test))]
struct MediatedGpioRegulatorDevice {
    domain: NativeVoltageDomainResource,
    proxy: Arc<dyn VoltageDomainProxy>,
    base: u64,
    default_state: u8,
    state: Mutex<MediatedRegulatorState>,
    resources: Box<[Resource]>,
}

#[cfg(any(target_arch = "aarch64", test))]
impl MediatedGpioRegulatorDevice {
    fn new(
        domain: NativeVoltageDomainResource,
        proxy: Arc<dyn VoltageDomainProxy>,
        base: u64,
        default_state: u8,
        claim: VoltageDomainClaim,
    ) -> Self {
        Self {
            domain,
            proxy,
            base,
            default_state,
            state: Mutex::new(MediatedRegulatorState {
                voltage: VerifiedVoltage::Unknown,
                lifecycle: RegulatorLifecycleState::Running,
                claim: Some(claim),
            }),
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

    fn state_for_voltage(&self, microvolt: u32) -> Option<u8> {
        self.domain
            .levels_uv
            .iter()
            .position(|level| *level == microvolt)
            .and_then(|index| u8::try_from(index).ok())
    }

    fn ensure_access(
        state: &MediatedRegulatorState,
        operation: &'static str,
    ) -> Result<(), DeviceError> {
        match state.lifecycle {
            RegulatorLifecycleState::Running => Ok(()),
            RegulatorLifecycleState::Suspended => Err(DeviceError::InvalidState {
                operation,
                detail: "mediated voltage-domain device is suspended".into(),
            }),
            RegulatorLifecycleState::Stopped => Err(DeviceError::InvalidState {
                operation,
                detail: "mediated voltage-domain device is permanently stopped".into(),
            }),
        }
    }

    fn reconcile_locked(&self, state: &mut MediatedRegulatorState) -> Result<u32, ScmiProxyError> {
        match self.proxy.voltage(self.domain.domain_id) {
            Ok(confirmed) => match self.state_for_voltage(confirmed) {
                Some(level) => {
                    state.voltage = VerifiedVoltage::Confirmed(level);
                    Ok(confirmed)
                }
                None => {
                    state.voltage = VerifiedVoltage::Unknown;
                    Err(ScmiProxyError::Firmware(format!(
                        "host reported unsupported {} uV for domain {}",
                        confirmed, self.domain.domain_id
                    )))
                }
            },
            Err(error) => {
                state.voltage = VerifiedVoltage::Unknown;
                Err(error)
            }
        }
    }

    fn restore_default_locked(
        &self,
        state: &mut MediatedRegulatorState,
        operation: &'static str,
    ) -> DeviceManagerResult<()> {
        let default_uv = self
            .voltage_for_state(self.default_state)
            .map_err(DeviceManagerError::Device)?;
        state.voltage = VerifiedVoltage::Unknown;
        if let Err(error) = self.proxy.restore_default(self.domain.domain_id) {
            let _ = self.reconcile_locked(state);
            return Err(DeviceManagerError::InvalidState {
                operation,
                detail: format!(
                    "host could not restore default voltage {default_uv} uV for domain {}: {error}",
                    self.domain.domain_id
                ),
            });
        }
        match self.reconcile_locked(state) {
            Ok(confirmed) if confirmed == default_uv => Ok(()),
            Ok(confirmed) => Err(DeviceManagerError::InvalidState {
                operation,
                detail: format!(
                    "host confirmed {confirmed} uV instead of default {default_uv} uV for domain \
                     {}",
                    self.domain.domain_id
                ),
            }),
            Err(error) => Err(DeviceManagerError::InvalidState {
                operation,
                detail: format!(
                    "host could not confirm default {default_uv} uV for domain {}: {error}",
                    self.domain.domain_id
                ),
            }),
        }
    }

    fn initialize(&self) -> DeviceManagerResult<()> {
        let mut state = self.state.lock_unpoisoned();
        if state.lifecycle != RegulatorLifecycleState::Running {
            return Err(DeviceManagerError::InvalidState {
                operation: "initialize mediated voltage-domain GPIO",
                detail: format!(
                    "domain {} cannot initialize from lifecycle state {:?}",
                    self.domain.domain_id, state.lifecycle
                ),
            });
        }
        self.restore_default_locked(&mut state, "initialize mediated voltage-domain GPIO")
    }

    fn settle_failed_initialize(&self) -> Result<(), NativePowerError> {
        let mut state = self.state.lock_unpoisoned();
        let confirmed_default = state.voltage == VerifiedVoltage::Confirmed(self.default_state);
        let Some(claim) = state.claim.as_mut() else {
            return Ok(());
        };
        if confirmed_default {
            claim.release_confirmed()?;
        } else {
            claim.isolate()?;
        }
        state.claim = None;
        Ok(())
    }
}

#[cfg(any(target_arch = "aarch64", test))]
impl Drop for MediatedGpioRegulatorDevice {
    fn drop(&mut self) {
        let (claim, lifecycle, voltage) = {
            let mut state = self.state.lock_unpoisoned();
            let lifecycle = state.lifecycle;
            let voltage = state.voltage;
            (state.claim.take(), lifecycle, voltage)
        };
        if claim.is_some() && lifecycle != RegulatorLifecycleState::Stopped {
            log::warn!(
                "mediated voltage domain {} dropped without confirmed stop (state={lifecycle:?}, \
                 voltage={voltage:?})",
                self.domain.domain_id
            );
        }
        drop(claim);
    }
}

#[cfg(any(target_arch = "aarch64", test))]
impl axdevice::DeviceLifecycle for MediatedGpioRegulatorDevice {
    fn reset(&self) -> DeviceManagerResult<()> {
        let mut state = self.state.lock_unpoisoned();
        if state.lifecycle == RegulatorLifecycleState::Stopped {
            return Err(DeviceManagerError::InvalidState {
                operation: "reset mediated voltage-domain GPIO",
                detail: format!("domain {} is permanently stopped", self.domain.domain_id),
            });
        }
        self.restore_default_locked(&mut state, "reset mediated voltage-domain GPIO")
    }

    fn suspend(&self) -> DeviceManagerResult<()> {
        let mut state = self.state.lock_unpoisoned();
        match state.lifecycle {
            RegulatorLifecycleState::Running => {
                state.lifecycle = RegulatorLifecycleState::Suspended;
                Ok(())
            }
            RegulatorLifecycleState::Suspended => Ok(()),
            RegulatorLifecycleState::Stopped => Err(DeviceManagerError::InvalidState {
                operation: "suspend mediated voltage-domain GPIO",
                detail: format!("domain {} is permanently stopped", self.domain.domain_id),
            }),
        }
    }

    fn resume(&self) -> DeviceManagerResult<()> {
        let mut state = self.state.lock_unpoisoned();
        match state.lifecycle {
            RegulatorLifecycleState::Suspended => {
                state.lifecycle = RegulatorLifecycleState::Running;
                Ok(())
            }
            RegulatorLifecycleState::Running => Ok(()),
            RegulatorLifecycleState::Stopped => Err(DeviceManagerError::InvalidState {
                operation: "resume mediated voltage-domain GPIO",
                detail: format!("domain {} is permanently stopped", self.domain.domain_id),
            }),
        }
    }

    fn stop(&self) -> DeviceManagerResult<()> {
        let mut state = self.state.lock_unpoisoned();
        match state.lifecycle {
            RegulatorLifecycleState::Stopped => Ok(()),
            RegulatorLifecycleState::Running | RegulatorLifecycleState::Suspended => {
                self.restore_default_locked(&mut state, "stop mediated voltage-domain GPIO")?;
                let Some(claim) = state.claim.as_mut() else {
                    return Err(DeviceManagerError::InvalidState {
                        operation: "stop mediated voltage-domain GPIO",
                        detail: format!(
                            "domain {} has no active ownership claim to release",
                            self.domain.domain_id
                        ),
                    });
                };
                claim
                    .release_confirmed()
                    .map_err(|error| DeviceManagerError::InvalidState {
                        operation: "release mediated voltage-domain claim",
                        detail: format!(
                            "default voltage is confirmed for domain {} but claim release failed: \
                             {error}",
                            self.domain.domain_id
                        ),
                    })?;
                state.claim = None;
                state.lifecycle = RegulatorLifecycleState::Stopped;
                Ok(())
            }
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
        let state = self.state.lock_unpoisoned();
        Self::ensure_access(&state, "read mediated voltage-domain GPIO")?;
        match state.voltage {
            VerifiedVoltage::Confirmed(level) => Ok(u64::from(level)),
            VerifiedVoltage::Unknown => Err(DeviceError::InvalidState {
                operation: "read mediated voltage-domain GPIO",
                detail: format!(
                    "physical voltage for domain {} is not confirmed",
                    self.domain.domain_id
                ),
            }),
        }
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
        let requested = value as u8;
        let target_uv = self.voltage_for_state(requested)?;
        let mut state = self.state.lock_unpoisoned();
        Self::ensure_access(&state, "write mediated voltage-domain GPIO")?;
        if state.voltage == VerifiedVoltage::Confirmed(requested) {
            return Ok(());
        }
        state.voltage = VerifiedVoltage::Unknown;
        match self.proxy.set_voltage(self.domain.domain_id, target_uv) {
            Ok(confirmed) if confirmed == target_uv => {
                state.voltage = VerifiedVoltage::Confirmed(requested);
                Ok(())
            }
            Ok(confirmed) => {
                let reconciled = self.reconcile_locked(&mut state);
                let detail = match reconciled {
                    Ok(actual) => format!(
                        "host confirmed {confirmed} uV instead of requested {target_uv} uV for \
                         domain {}; physical voltage is {actual} uV",
                        self.domain.domain_id
                    ),
                    Err(error) => format!(
                        "host confirmed {confirmed} uV instead of requested {target_uv} uV for \
                         domain {}; read-back failed: {error}",
                        self.domain.domain_id
                    ),
                };
                Err(DeviceError::InvalidState {
                    operation: "confirm mediated voltage-domain GPIO",
                    detail,
                })
            }
            Err(error) => {
                let _ = self.reconcile_locked(&mut state);
                Err(DeviceError::InvalidState {
                    operation: "set mediated voltage-domain GPIO",
                    detail: format!(
                        "host rejected domain {} voltage {target_uv} uV: {error}",
                        self.domain.domain_id
                    ),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use axdevice::{
        DeviceGraphBuilder, DeviceNodeId, DeviceNodeSpec, DeviceRuntime, DeviceRuntimeBuilder,
        ResourcePools, RuntimeAccessPorts,
    };
    use axdevice_base::{AccessWidth, BusKind, Device, DeviceVcpuId};
    use rdif_cpufreq::native::{
        NativePowerResources, claim_voltage_domain, publish_native_power_resources,
        recover_voltage_domain, reset_host_state_for_test,
    };

    use super::*;
    use crate::native_power::test_serial_guard;

    struct FakeVoltageProxy {
        on_write: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        actual_uv: Mutex<u32>,
        calls: AtomicUsize,
        restore_calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        fail_voltage: AtomicBool,
        fail_set_before: AtomicBool,
        fail_set_after_write: AtomicBool,
        fail_restore_before: AtomicBool,
        fail_restore_after_write: AtomicBool,
    }

    impl FakeVoltageProxy {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                on_write: Mutex::new(None),
                actual_uv: Mutex::new(3_300_000),
                calls: AtomicUsize::new(0),
                restore_calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                fail_voltage: AtomicBool::new(false),
                fail_set_before: AtomicBool::new(false),
                fail_set_after_write: AtomicBool::new(false),
                fail_restore_before: AtomicBool::new(false),
                fail_restore_after_write: AtomicBool::new(false),
            })
        }

        fn actual_uv(&self) -> u32 {
            *self.actual_uv.lock_unpoisoned()
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn restore_calls(&self) -> usize {
            self.restore_calls.load(Ordering::SeqCst)
        }
    }

    impl VoltageDomainProxy for FakeVoltageProxy {
        fn voltage(&self, domain_id: u32) -> Result<u32, ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            if self.fail_voltage.load(Ordering::SeqCst) {
                return Err(ScmiProxyError::Firmware(
                    "injected voltage read-back failure".into(),
                ));
            }
            Ok(self.actual_uv())
        }

        fn set_voltage(&self, domain_id: u32, microvolt: u32) -> Result<u32, ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.on_write.lock_unpoisoned().take();
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            if self.fail_set_before.swap(false, Ordering::SeqCst) {
                self.active.fetch_sub(1, Ordering::SeqCst);
                return Err(ScmiProxyError::Firmware(
                    "injected pre-write failure".into(),
                ));
            }
            *self.actual_uv.lock_unpoisoned() = microvolt;
            if self.fail_set_after_write.swap(false, Ordering::SeqCst) {
                self.active.fetch_sub(1, Ordering::SeqCst);
                return Err(ScmiProxyError::Firmware(
                    "injected post-write read-back failure".into(),
                ));
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(microvolt)
        }

        fn restore_default(&self, domain_id: u32) -> Result<(), ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            self.restore_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_restore_before.swap(false, Ordering::SeqCst) {
                return Err(ScmiProxyError::Firmware("injected restore failure".into()));
            }
            *self.actual_uv.lock_unpoisoned() = 3_300_000;
            if self.fail_restore_after_write.swap(false, Ordering::SeqCst) {
                return Err(ScmiProxyError::Firmware(
                    "injected restore read-back failure".into(),
                ));
            }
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

    fn setup_host() {
        reset_host_state_for_test();
        let mut manifest = NativePowerResources::default();
        manifest.voltage_domains.push(domain());
        publish_native_power_resources(manifest).unwrap();
    }

    fn new_device(
        proxy: Arc<FakeVoltageProxy>,
        base: u64,
        owner_vm: usize,
    ) -> MediatedGpioRegulatorDevice {
        let claim = claim_voltage_domain(owner_vm, 0, proxy.clone()).unwrap();
        claim.mark_touched().unwrap();
        MediatedGpioRegulatorDevice::new(domain(), proxy, base, 1, claim)
    }

    struct FailingModel {
        base: u64,
    }

    impl axdevice::DeviceModel for FailingModel {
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
            axdevice::DeviceFirmwareSpec::None
        }

        fn build(
            &self,
            context: &mut axdevice::DeviceBuildContext<'_>,
        ) -> axdevice::DeviceManagerResult<axdevice::DeviceBundle> {
            let slot = axdevice::ResourceSlot::new("registers")?;
            let _ = context.mmio(&slot)?;
            Err(DeviceManagerError::InvalidState {
                operation: "inject later device build failure",
                detail: "intentional later device failure".into(),
            })
        }
    }

    fn build_model_runtime(
        proxy: Arc<FakeVoltageProxy>,
    ) -> Result<DeviceRuntime, DeviceManagerError> {
        let base = mediated_regulator_gpio_base(0);
        let model = Arc::new(MediatedGpioRegulatorModel::new(domain(), proxy, base, 1));
        let mut builder = DeviceGraphBuilder::new();
        builder
            .add(DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("mediated-vccio").unwrap(),
                model,
            ))
            .unwrap();
        let mut pools = ResourcePools::new();
        pools
            .allow_fixed_mmio(base..base + MEDIATED_REGULATOR_GPIO_SIZE)
            .unwrap();
        let graph = builder.declare().unwrap().resolve(pools).unwrap();
        let mut runtime_builder = DeviceRuntimeBuilder::new(RuntimeAccessPorts::new());
        runtime_builder.build_graph_nodes(graph.nodes(), graph.resource_plan())?;
        runtime_builder.finish(graph.resource_plan())
    }

    fn build_model_with_later_failure(
        proxy: Arc<FakeVoltageProxy>,
    ) -> Result<DeviceRuntime, DeviceManagerError> {
        let base = mediated_regulator_gpio_base(0);
        let failing_base = mediated_regulator_gpio_base(1);
        let mut builder = DeviceGraphBuilder::new();
        builder
            .add(DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("a-mediated-vccio").unwrap(),
                Arc::new(MediatedGpioRegulatorModel::new(domain(), proxy, base, 1)),
            ))
            .unwrap();
        builder
            .add(DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("z-failing-device").unwrap(),
                Arc::new(FailingModel { base: failing_base }),
            ))
            .unwrap();
        let mut pools = ResourcePools::new();
        pools
            .allow_fixed_mmio(base..base + MEDIATED_REGULATOR_GPIO_SIZE)
            .unwrap();
        pools
            .allow_fixed_mmio(failing_base..failing_base + MEDIATED_REGULATOR_GPIO_SIZE)
            .unwrap();
        let graph = builder.declare().unwrap().resolve(pools).unwrap();
        let mut runtime_builder = DeviceRuntimeBuilder::new(RuntimeAccessPorts::new());
        runtime_builder.build_graph_nodes(graph.nodes(), graph.resource_plan())?;
        runtime_builder.finish(graph.resource_plan())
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
    fn gpio_writes_validate_state_and_reconcile_sequential_changes() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = new_device(proxy.clone(), base, 1);
        let mut context = NullContext;
        device
            .initialize()
            .expect("host default voltage must be confirmed");
        assert_eq!(proxy.restore_calls(), 1);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 1);

        device.write(&access(base), 0, &mut context).unwrap();
        assert_eq!(proxy.calls(), 1);
        assert_eq!(proxy.actual_uv(), 1_800_000);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 0);
        // The fast path is valid only for a confirmed identical state.
        device.write(&access(base), 0, &mut context).unwrap();
        assert_eq!(proxy.calls(), 1);

        device.write(&access(base), 1, &mut context).unwrap();
        assert_eq!(proxy.calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 1);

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

        axdevice::DeviceLifecycle::stop(&device).unwrap();
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert!(matches!(
            device.read(&access(base), &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        assert!(matches!(
            device.write(&access(base), 0, &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
    }

    #[test]
    fn post_write_failure_without_readback_stays_unknown_until_confirmed() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = new_device(proxy.clone(), base, 1);
        let mut context = NullContext;
        device.initialize().unwrap();

        // The hardware write happens, then both the setter and the read-back
        // fail. The cache must be Unknown instead of retaining the old level.
        proxy.fail_set_after_write.store(true, Ordering::SeqCst);
        proxy.fail_voltage.store(true, Ordering::SeqCst);
        assert!(matches!(
            device.write(&access(base), 0, &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        assert_eq!(proxy.calls(), 1);
        assert_eq!(proxy.actual_uv(), 1_800_000);
        assert!(matches!(
            device.read(&access(base), &mut context),
            Err(DeviceError::InvalidState { .. })
        ));

        // Unknown state cannot take the same-value fast path: the next write
        // must reach the proxy and establish a confirmed level again.
        proxy.fail_voltage.store(false, Ordering::SeqCst);
        device.write(&access(base), 0, &mut context).unwrap();
        assert_eq!(proxy.calls(), 2);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 0);

        // A post-write failure whose read-back succeeds confirms the actual
        // rail level rather than reporting the stale cached level.
        proxy.fail_set_after_write.store(true, Ordering::SeqCst);
        assert!(matches!(
            device.write(&access(base), 1, &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        assert_eq!(proxy.calls(), 3);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 1);
        device.write(&access(base), 1, &mut context).unwrap();
        assert_eq!(proxy.calls(), 3);

        axdevice::DeviceLifecycle::stop(&device).unwrap();
    }

    #[test]
    fn lifecycle_suspend_resume_reset_and_stop_confirm_default_and_release_claim() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = new_device(proxy.clone(), base, 1);
        let mut context = NullContext;
        device.initialize().unwrap();
        device.write(&access(base), 0, &mut context).unwrap();
        assert_eq!(proxy.actual_uv(), 1_800_000);

        axdevice::DeviceLifecycle::reset(&device).unwrap();
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 1);

        device.write(&access(base), 0, &mut context).unwrap();
        axdevice::DeviceLifecycle::suspend(&device).unwrap();
        assert_eq!(proxy.actual_uv(), 1_800_000);
        assert_eq!(proxy.restore_calls(), 2);
        assert!(matches!(
            device.read(&access(base), &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        assert!(matches!(
            device.write(&access(base), 1, &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        axdevice::DeviceLifecycle::suspend(&device).unwrap();
        axdevice::DeviceLifecycle::resume(&device).unwrap();
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 0);

        axdevice::DeviceLifecycle::stop(&device).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        // Repeated stop is a successful no-op and does not touch hardware.
        axdevice::DeviceLifecycle::stop(&device).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        assert!(matches!(
            axdevice::DeviceLifecycle::reset(&device),
            Err(DeviceManagerError::InvalidState { .. })
        ));
        assert!(matches!(
            device.read(&access(base), &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        // Successful stop released the domain claim while the device remains
        // alive for the runtime's lifecycle bookkeeping.
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        let restore_before_drop = proxy.restore_calls();
        drop(device);
        assert_eq!(proxy.restore_calls(), restore_before_drop);
        drop(replacement);
    }

    #[test]
    fn stop_failure_retains_device_and_claim_until_retry_succeeds() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = new_device(proxy.clone(), base, 1);
        let mut context = NullContext;
        device.initialize().unwrap();
        device.write(&access(base), 0, &mut context).unwrap();

        proxy.fail_restore_before.store(true, Ordering::SeqCst);
        assert!(matches!(
            axdevice::DeviceLifecycle::stop(&device),
            Err(DeviceManagerError::InvalidState {
                operation: "stop mediated voltage-domain GPIO",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 1_800_000);
        assert_eq!(device.read(&access(base), &mut context).unwrap(), 0);
        assert!(matches!(
            claim_voltage_domain(2, 0, proxy.clone()),
            Err(rdif_cpufreq::native::NativePowerError::ResourceConflict(_))
        ));

        axdevice::DeviceLifecycle::stop(&device).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        drop(replacement);
        drop(device);
    }

    #[test]
    fn stop_after_write_readback_failure_remains_unknown_and_releases_only_on_retry() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = new_device(proxy.clone(), base, 1);
        let mut context = NullContext;
        device.initialize().unwrap();
        device.write(&access(base), 0, &mut context).unwrap();

        proxy.fail_restore_after_write.store(true, Ordering::SeqCst);
        proxy.fail_voltage.store(true, Ordering::SeqCst);
        assert!(matches!(
            axdevice::DeviceLifecycle::stop(&device),
            Err(DeviceManagerError::InvalidState {
                operation: "stop mediated voltage-domain GPIO",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert!(matches!(
            device.read(&access(base), &mut context),
            Err(DeviceError::InvalidState { .. })
        ));
        assert!(matches!(
            claim_voltage_domain(2, 0, proxy.clone()),
            Err(rdif_cpufreq::native::NativePowerError::ResourceConflict(_))
        ));

        proxy.fail_voltage.store(false, Ordering::SeqCst);
        axdevice::DeviceLifecycle::stop(&device).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        drop(replacement);
        drop(device);
    }

    #[test]
    fn concurrent_writes_keep_hardware_and_confirmed_state_linearizable() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = Arc::new(new_device(proxy.clone(), base, 1));
        device.initialize().unwrap();

        let (entered, in_flight) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *proxy.on_write.lock_unpoisoned() = Some((entered, resume));
        let first = device.clone();
        let writer = thread::spawn(move || first.write(&access(base), 0, &mut NullContext));
        in_flight.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = device.clone();
        let (attempted, observed) = mpsc::channel();
        let follower = thread::spawn(move || {
            attempted.send(second.state.try_lock().is_err()).unwrap();
            second.write(&access(base), 1, &mut NullContext)
        });
        let locked = observed.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        writer.join().unwrap().unwrap();
        follower.join().unwrap().unwrap();
        assert_eq!(locked, Ok(true));
        assert_eq!(proxy.calls(), 2);
        assert_eq!(proxy.max_active.load(Ordering::SeqCst), 1);
        assert_eq!(device.read(&access(base), &mut NullContext).unwrap(), 1);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        axdevice::DeviceLifecycle::stop(device.as_ref()).unwrap();
    }

    #[test]
    fn model_build_registers_lifecycle_and_claims_domain_until_stop() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let runtime = build_model_runtime(proxy.clone()).unwrap();
        assert_eq!(proxy.restore_calls(), 1);

        // A second consumer cannot even restore or touch the domain while the
        // first runtime owns it.
        assert!(matches!(
            build_model_runtime(proxy.clone()),
            Err(DeviceManagerError::ResourceConflict {
                operation: "claim mediated voltage domain",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 1);

        runtime.reset_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 2);
        runtime.suspend_lifecycle_devices().unwrap();
        runtime.resume_lifecycle_devices().unwrap();
        runtime.stop_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        // The lifecycle capability is registered and repeated stop is safe.
        runtime.stop_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 3);

        let next = build_model_runtime(proxy.clone()).unwrap();
        assert_eq!(proxy.restore_calls(), 4);
        next.stop_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 5);
        drop(runtime);
        drop(next);
    }

    #[test]
    fn prepare_failure_with_confirmed_default_releases_claim() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        // Restore writes the default rail but reports failure; the fresh
        // read-back still proves the default level, so the claim is safe to
        // release while the prepare error is propagated.
        proxy.fail_restore_after_write.store(true, Ordering::SeqCst);
        assert!(matches!(
            build_model_runtime(proxy.clone()),
            Err(DeviceManagerError::InvalidState {
                operation: "initialize mediated voltage-domain GPIO",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 1);
        assert_eq!(proxy.actual_uv(), 3_300_000);

        let runtime = build_model_runtime(proxy.clone()).unwrap();
        assert_eq!(proxy.restore_calls(), 2);
        runtime.stop_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 3);
    }

    #[test]
    fn prepare_failure_without_readback_isolates_until_host_recovery() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        proxy.fail_restore_after_write.store(true, Ordering::SeqCst);
        proxy.fail_voltage.store(true, Ordering::SeqCst);
        assert!(matches!(
            build_model_runtime(proxy.clone()),
            Err(DeviceManagerError::InvalidState {
                operation: "initialize mediated voltage-domain GPIO",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 1);
        assert_eq!(proxy.actual_uv(), 3_300_000);

        // The failed prepare left the rail unconfirmed; another VM must not
        // be allowed to claim the domain as idle.
        assert!(matches!(
            build_model_runtime(proxy.clone()),
            Err(DeviceManagerError::ResourceConflict {
                operation: "claim mediated voltage domain",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 1);

        proxy.fail_voltage.store(false, Ordering::SeqCst);
        recover_voltage_domain(0).unwrap();
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);

        let runtime = build_model_runtime(proxy.clone()).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        runtime.stop_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 4);
    }

    #[test]
    fn stop_failure_then_abnormal_drop_isolates_until_host_recovery() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        let base = mediated_regulator_gpio_base(0);
        let device = new_device(proxy.clone(), base, 1);
        let mut context = NullContext;
        device.initialize().unwrap();
        device.write(&access(base), 0, &mut context).unwrap();

        proxy.fail_restore_after_write.store(true, Ordering::SeqCst);
        proxy.fail_voltage.store(true, Ordering::SeqCst);
        assert!(matches!(
            axdevice::DeviceLifecycle::stop(&device),
            Err(DeviceManagerError::InvalidState {
                operation: "stop mediated voltage-domain GPIO",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);
        assert!(matches!(
            device.read(&access(base), &mut context),
            Err(DeviceError::InvalidState { .. })
        ));

        let restore_before_drop = proxy.restore_calls();
        drop(device);
        assert_eq!(proxy.restore_calls(), restore_before_drop);
        assert!(matches!(
            claim_voltage_domain(2, 0, proxy.clone()),
            Err(rdif_cpufreq::native::NativePowerError::ResourceConflict(_))
        ));

        proxy.fail_voltage.store(false, Ordering::SeqCst);
        recover_voltage_domain(0).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        drop(replacement);
    }

    #[test]
    fn later_device_build_failure_rolls_back_mediated_regulator() {
        let _guard = test_serial_guard();
        setup_host();
        let proxy = FakeVoltageProxy::new();
        assert!(matches!(
            build_model_with_later_failure(proxy.clone()),
            Err(DeviceManagerError::InvalidState {
                operation: "inject later device build failure",
                ..
            })
        ));
        assert_eq!(proxy.restore_calls(), 2);
        assert_eq!(proxy.actual_uv(), 3_300_000);

        let runtime = build_model_runtime(proxy.clone()).unwrap();
        assert_eq!(proxy.restore_calls(), 3);
        runtime.stop_lifecycle_devices().unwrap();
        assert_eq!(proxy.restore_calls(), 4);
    }
}
