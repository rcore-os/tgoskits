extern crate alloc;

use alloc::{borrow::ToOwned, boxed::Box, format, string::String, sync::Arc};
use core::{
    hint::spin_loop,
    mem,
    sync::atomic::{AtomicU8, Ordering},
};

use ax_virtio_input::Input;
use ax_virtio_transport::{Device, DeviceType, Error as VirtIoError, Interrupt, InterruptStatus};
use dma_api::DeviceDma;
use rdif_input::{
    AbsInfo, Event, EventType, HardIrqHandler, InputDeviceId, InputError, InputEvent,
};
use rdrive::{DriverGeneric, PlatformDevice, probe::OnProbeError};

use crate::{BindingInfo, PciIrqRequirement, binding_info_from_pci, input::PlatformDeviceInput};

crate::model_register!(
    name: "VirtIO Input",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_pci,
    }],
);

const IRQ_ENABLED: u8 = 1;
const IRQ_ACTIVE: u8 = 2;

fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    if crate::pci::virtio::virtio_endpoint_type(probe.endpoint()) != Some(DeviceType::Input) {
        return Err(OnProbeError::NotMatch);
    }
    let info = binding_info_from_pci(probe.info(), PciIrqRequirement::Optional)?;
    let dma = super::require_direct_coherent_pci_dma(&probe, "virtio-input")?;
    // INTx remains masked until the runtime has installed and enabled its action.
    let (device, intx) = crate::pci::virtio::take_virtio_input_transport(probe.endpoint_mut())?;
    let mut dev = VirtIoInputDevice::new(device, &dma).map_err(probe_error)?;
    dev.intx = Some(intx);
    register(probe.into_platform_device(), dev, info);
    Ok(())
}

pub(super) fn register_fdt_transport(
    info: &rdrive::register::FdtInfo<'_>,
    platform: PlatformDevice,
    device: Device,
) -> Result<(), OnProbeError> {
    let dma = super::require_direct_coherent_fdt_dma(info, "virtio-input")?;
    let binding = crate::binding_info_from_fdt(info)?;
    register_transport_with_info(platform, device, binding, dma)
}

/// Registers a VirtIO input device with no pre-resolved interrupt binding.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the VirtIO input device cannot be initialized.
pub fn register_transport(
    plat_dev: PlatformDevice,
    device: Device,
    dma: DeviceDma,
) -> Result<(), OnProbeError> {
    register_transport_with_info(plat_dev, device, BindingInfo::empty(), dma)
}

/// Registers a VirtIO input device with explicit interrupt binding metadata.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the VirtIO input device cannot be initialized.
pub fn register_transport_with_info(
    plat_dev: PlatformDevice,
    device: Device,
    info: BindingInfo,
    dma: DeviceDma,
) -> Result<(), OnProbeError> {
    let dev = VirtIoInputDevice::new(device, &dma).map_err(probe_error)?;
    register(plat_dev, dev, info);
    Ok(())
}

struct VirtIoInputDevice {
    intx: Option<crate::pci::VirtioPciIntxControl>,
    raw: Option<Input>,
    interrupt: Option<Interrupt>,
    irq_state: Arc<AtomicU8>,
    device_id: InputDeviceId,
    name: String,
    physical_location: String,
    unique_id: String,
}

impl DriverGeneric for VirtIoInputDevice {
    fn name(&self) -> &str {
        &self.name
    }
}

impl rdif_input::Interface for VirtIoInputDevice {
    fn device_id(&self) -> InputDeviceId {
        self.device_id
    }

    fn physical_location(&self) -> &str {
        &self.physical_location
    }

    fn unique_id(&self) -> &str {
        &self.unique_id
    }

    fn get_event_bits(&mut self, ty: EventType, out: &mut [u8]) -> Result<bool, InputError> {
        self.raw
            .as_mut()
            .ok_or(InputError::NotAvailable)?
            .event_bits(ty as u8, out)
            .map_err(map_input_err)
    }

    fn read_event(&mut self) -> Result<InputEvent, InputError> {
        let event = self
            .raw
            .as_mut()
            .ok_or(InputError::NotAvailable)?
            .read_event();
        if !matches!(event, Ok(_) | Err(VirtIoError::NotReady)) {
            self.stop();
        }
        event.map_err(map_input_err)
    }

    fn get_prop_bits(&mut self, out: &mut [u8]) -> Result<usize, InputError> {
        self.raw
            .as_mut()
            .ok_or(InputError::NotAvailable)?
            .prop_bits(out)
            .map_err(map_input_err)
    }

    fn get_abs_info(&mut self, axis: u8) -> Result<AbsInfo, InputError> {
        self.raw
            .as_mut()
            .ok_or(InputError::NotAvailable)?
            .abs_info(axis)
            .map_err(map_input_err)
    }

    fn enable_irq(&mut self) {
        let Some(raw) = &self.raw else {
            return;
        };
        if self.interrupt.is_some() {
            return;
        }
        self.irq_state.fetch_or(IRQ_ENABLED, Ordering::Release);
        raw.set_event_notifications(true);
        // The runtime must already have enabled the action and will recheck
        // the event ring for completions that preceded re-enabling delivery.
        if let Some(intx) = &mut self.intx {
            intx.enable();
        }
    }

    fn disable_irq(&mut self) {
        self.mask_irq();
    }

    fn take_irq_handler(&mut self) -> Option<HardIrqHandler> {
        let mut interrupt = self.interrupt.take()?;
        let state = Arc::clone(&self.irq_state);
        Some(Box::new(move || handle_irq(&state, &mut interrupt)))
    }
}

impl Drop for VirtIoInputDevice {
    fn drop(&mut self) {
        self.stop();
    }
}

impl VirtIoInputDevice {
    fn new(device: Device, dma: &DeviceDma) -> Result<Self, VirtIoError> {
        // SAFETY: probe provides the exclusive device and binds coherent,
        // untranslated DMA for the same requester before registration.
        let mut raw = unsafe { Input::new(device, dma) }?;
        let name = raw.name().unwrap_or_else(|_| "<unknown>".to_owned());
        let device_id = raw.ids()?;
        let physical_location = format!(
            "virtio-input/{:04x}:{:04x}:{:04x}:{:04x}",
            device_id.bus_type, device_id.vendor, device_id.product, device_id.version
        );
        let unique_id = format!(
            "virtio-{:04x}-{:04x}-{:04x}-{:04x}-{}",
            device_id.bus_type, device_id.vendor, device_id.product, device_id.version, name
        );
        let interrupt = raw.take_interrupt()?;
        Ok(Self {
            intx: None,
            raw: Some(raw),
            interrupt: Some(interrupt),
            irq_state: Arc::new(AtomicU8::new(0)),
            device_id,
            name,
            physical_location,
            unique_id,
        })
    }
}

fn probe_error(err: VirtIoError) -> OnProbeError {
    OnProbeError::other(format!("failed to initialize virtio-input: {err:?}"))
}

fn register(plat_dev: PlatformDevice, dev: VirtIoInputDevice, info: BindingInfo) {
    let irq = plat_dev.register_input_with_info(dev, info);
    log::info!("registered virtio input device irq={irq:?}");
}

impl VirtIoInputDevice {
    fn stop(&mut self) {
        self.mask_irq();
        if let Some(raw) = self.raw.take() {
            // The action owns its endpoint. Closing the gate excludes new
            // acknowledgements; wait for any active acknowledgement to leave.
            // No IRQ callback takes the task lock or touches queue backing.
            for _ in 0..10_000 {
                if self.irq_state.load(Ordering::Acquire) & IRQ_ACTIVE == 0 {
                    if let Err(error) = raw.shutdown() {
                        log::error!("virtio-input reset failed; DMA quarantined: {error:?}");
                    }
                    return;
                }
                spin_loop();
            }
            log::error!("virtio-input IRQ did not quiesce; device and DMA quarantined");
            mem::forget(raw);
        }
    }

    fn mask_irq(&mut self) {
        self.irq_state.fetch_and(!IRQ_ENABLED, Ordering::AcqRel);
        if let Some(intx) = &mut self.intx {
            intx.disable();
        }
        if let Some(raw) = &self.raw {
            raw.set_event_notifications(false);
        }
    }
}

fn handle_irq(state: &AtomicU8, interrupt: &mut Interrupt) -> Event {
    if state
        .compare_exchange(
            IRQ_ENABLED,
            IRQ_ENABLED | IRQ_ACTIVE,
            Ordering::Acquire,
            Ordering::Relaxed,
        )
        .is_err()
    {
        return Event::none();
    }
    let status = interrupt.ack();
    state.fetch_and(!IRQ_ACTIVE, Ordering::Release);
    Event {
        handled: !status.is_empty(),
        input_ready: status.contains(InterruptStatus::QUEUE_INTERRUPT),
    }
}

fn map_input_err(err: VirtIoError) -> InputError {
    match err {
        VirtIoError::Unsupported => InputError::NotSupported,
        VirtIoError::NotReady => InputError::Again,
        _ => InputError::Other(Box::new(err)),
    }
}

#[cfg(test)]
mod tests;
