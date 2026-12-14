//! Device-graph factory for the x86 CMOS platform device.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axdevice::*;
use axdevice_base::*;
use axvm_types::VmMemMappingType;

use super::{irq::RTC_GSI, runtime_port::X86TimerHandle};
use crate::{
    AxVmResult,
    config::AxVMConfig,
    host::{HostTimer, HostTimerAction, default_host},
    sync::MutexExt,
};

pub(super) fn guest_low_memory_size(config: &AxVMConfig) -> AxVmResult<u64> {
    config
        .memory_regions()
        .iter()
        .filter(|region| region.map_type == VmMemMappingType::MapAlloc && region.gpa == 0)
        .map(|region| {
            u64::try_from(region.size)
                .map_err(|_| crate::AxVmError::invalid_config("x86 guest RAM size exceeds 64 bits"))
        })
        .next()
        .transpose()?
        .ok_or_else(|| crate::AxVmError::invalid_config("x86 firmware requires guest RAM at GPA 0"))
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
        DeviceRequirements::new()
            .with_pio(
                ResourceSlot::new("registers")?,
                2,
                1,
                ResourceRequest::Fixed(0x70),
            )?
            .with_wired_irq(
                ResourceSlot::new("periodic")?,
                InterruptControllerId::new(0),
                InterruptTrigger::EdgeTriggered,
                InterruptSharing::Exclusive,
                ResourceRequest::Fixed(ControllerInputId::new(RTC_GSI)),
            )
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::interfaces(
            None,
            Some(std::vec![AcpiContributionSpec::Conventional(
                AcpiDeviceSpec::new("RTC0", "PNP0B00")
                    .with_register(
                        ResourceSlot::new("registers").expect("static CMOS slot is valid"),
                    )
                    .with_interrupt(
                        ResourceSlot::new("periodic").expect("static RTC slot is valid")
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
        let device = Arc::new(PeriodicCmos {
            state: Mutex::new(PeriodicState::new(self.low_memory_size)),
            low_memory_size: self.low_memory_size,
            irq: context.irq(&ResourceSlot::new("periodic")?)?,
            pending: Arc::new(AtomicBool::new(false)),
            resources: [
                Resource::PortRange {
                    base: 0x70,
                    size: 2,
                },
                Resource::IrqLine {
                    line: RTC_GSI as u32,
                    trigger: InterruptTriggerMode::EdgeTriggered,
                },
            ],
        });
        Ok(
            DeviceBundle::from_registration(DeviceRegistration::Device(device.clone()))
                .with_lifecycle(device),
        )
    }
}

struct PeriodicCmos {
    state: Mutex<PeriodicState>,
    low_memory_size: u64,
    irq: IrqLine,
    pending: Arc<AtomicBool>,
    resources: [Resource; 2],
}

struct PeriodicState {
    cmos: X86CmosDevice,
    index: u8,
    rate: u8,
    enabled: bool,
    timer: Option<X86TimerHandle>,
    suspended: bool,
}

impl PeriodicState {
    fn new(memory: u64) -> Self {
        Self {
            cmos: X86CmosDevice::new(memory),
            index: 0,
            rate: 6,
            enabled: false,
            timer: None,
            suspended: false,
        }
    }

    fn cancel(&mut self) -> DeviceResult {
        if let Some(handle) = self.timer {
            default_host()
                .cancel_timer_and_wait(handle)
                .map_err(|e| DeviceError::Unsupported {
                    operation: "cancel RTC timer",
                    detail: e.to_string(),
                })?;
            self.timer = None;
        }
        Ok(())
    }

    fn reprogram(&mut self, device: &PeriodicCmos) -> DeviceResult {
        self.cancel()?;
        if !self.enabled || self.rate == 0 || self.suspended {
            return Ok(());
        }
        let rate = if self.rate <= 2 {
            self.rate + 7
        } else {
            self.rate
        };
        // Coalesce high-frequency ticks to leave execution time for the nested guest.
        let period = Duration::from_nanos((1_000_000_000u64 << (rate - 1)) / 32768)
            .max(Duration::from_millis(5));
        let now =
            Duration::from_nanos(ax_std::os::arceos::modules::ax_hal::time::monotonic_time_nanos());
        let pending = device.pending.clone();
        let irq = device.irq.clone();
        let mut deadline = now + period;
        self.timer = Some(
            default_host()
                .register_restartable_timer(
                    deadline,
                    Box::new(move |now| {
                        // Register C acknowledges the latched periodic interrupt. The
                        // callback never takes the device lock held during cancellation.
                        pending.store(true, Ordering::Release);
                        if irq.pulse().is_err() {
                            pending.store(false, Ordering::Release);
                        }
                        deadline += period;
                        if deadline <= now {
                            deadline = now + period;
                        }
                        HostTimerAction::Rearm(deadline)
                    }),
                )
                .map_err(|e| DeviceError::Unsupported {
                    operation: "arm RTC timer",
                    detail: e.to_string(),
                })?,
        );
        Ok(())
    }
}

impl Device for PeriodicCmos {
    fn name(&self) -> &str {
        "x86-cmos"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(&self, access: &DeviceAccess, context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        let state = self.state.lock_unpoisoned();
        let value = state.cmos.read(access, context)?;
        if access.address() == 0x71
            && state.index == 0xc
            && self.pending.swap(false, Ordering::AcqRel)
        {
            return Ok(0xc0);
        }
        Ok(value)
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        let mut state = self.state.lock_unpoisoned();
        state.cmos.write(access, value, context)?;
        match (access.address(), state.index) {
            (0x70, _) => state.index = value as u8 & 0x7f,
            (0x71, 0xa) if state.rate != value as u8 & 15 => {
                state.rate = value as u8 & 15;
                state.reprogram(self)?;
            }
            (0x71, 0xb) if state.enabled != (value & 64 != 0) => {
                state.enabled = value & 64 != 0;
                state.reprogram(self)?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl DeviceLifecycle for PeriodicCmos {
    fn reset(&self) -> DeviceManagerResult {
        let mut state = self.state.lock_unpoisoned();
        state.cancel()?;
        self.pending.store(false, Ordering::Release);
        *state = PeriodicState::new(self.low_memory_size);
        Ok(())
    }

    fn suspend(&self) -> DeviceManagerResult {
        let mut state = self.state.lock_unpoisoned();
        state.cancel()?;
        state.suspended = true;
        Ok(())
    }

    fn resume(&self) -> DeviceManagerResult {
        let mut state = self.state.lock_unpoisoned();
        state.suspended = false;
        state.reprogram(self)?;
        Ok(())
    }

    fn stop(&self) -> DeviceManagerResult {
        self.suspend()
    }
}
