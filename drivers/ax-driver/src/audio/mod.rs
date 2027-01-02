//! PCM devices registered through rdrive and transferred to one audio runtime.
use alloc::{boxed::Box, string::String, vec::Vec};

pub use rdif_audio::{
    AudioDevice, Config, Control, ControlStep, DataGroup, Direction, Error, Finish, Format,
    GroupId, GroupMask, HardIrq, IrqAck, IrqEndpoint, IrqSourceId, Parts, Progress, Run, StreamId,
    StreamInfo,
};
use rdrive::DriverGeneric;

use crate::{
    BindingInfo,
    registration::{BoundDevice, TakeRegistered, register_bound_device},
};

#[cfg(all(feature = "esp32s31-audio", target_arch = "riscv32"))]
mod esp32s31;
#[cfg(all(feature = "esp32s31-audio", target_arch = "riscv32"))]
pub use esp32s31::register_esp32s31_audio;
#[cfg(all(feature = "esp32s31-audio", target_arch = "riscv32"))]
pub use esp32s31_audio::{
    AudioLayout, AudioLeaseState, DmaResource, Esp32s31AudioLease, Esp32s31AudioResources,
    GdmaChannelResource, GpioPins, MmioResource,
};
#[cfg(feature = "intel-hda")]
mod hda;
#[cfg(any(
    feature = "sg200x-audio",
    feature = "virtio-snd",
    all(feature = "esp32s31-audio", target_arch = "riscv32")
))]
mod locking;
#[cfg(any(feature = "intel-hda", feature = "virtio-snd"))]
mod pci;
#[cfg(feature = "sg200x-audio")]
mod sg2002;
#[cfg(feature = "virtio-snd")]
mod virtio;

/// A discovered device whose capability can be transferred out exactly once.
struct PlatformAudioDevice {
    name: String,
    device: Option<Box<dyn AudioDevice>>,
    binding: BindingInfo,
}

impl DriverGeneric for PlatformAudioDevice {
    fn name(&self) -> &str {
        &self.name
    }
}

impl BoundDevice for PlatformAudioDevice {
    fn binding_info(&self) -> &BindingInfo {
        &self.binding
    }
}

impl TakeRegistered for PlatformAudioDevice {
    type Output = (Box<dyn AudioDevice>, BindingInfo);

    fn take_registered(&mut self) -> Option<Self::Output> {
        self.device
            .take()
            .map(|device| (device, self.binding.clone()))
    }
}

/// Registers portable audio with the platform bindings for its IRQ endpoints.
pub trait PlatformDeviceAudio {
    /// Registers `device` on this platform device with its interrupt bindings.
    ///
    /// The capability is published as a one-shot resource: a later runtime can
    /// take it from rdrive, but it is never returned twice.
    fn register_audio(self, device: impl AudioDevice, binding: BindingInfo);
}

impl PlatformDeviceAudio for rdrive::PlatformDevice {
    fn register_audio(self, device: impl AudioDevice, binding: BindingInfo) {
        let name = device.name().into();
        register_bound_device(
            self,
            PlatformAudioDevice {
                name,
                device: Some(Box::new(device)),
                binding,
            },
        );
    }
}

/// Moves each available device out of the registry. A later call may take new
/// devices, but previously transferred devices will never be returned again.
/// Install the IRQ actions before starting control or data operations. Resolve
/// each endpoint through `BindingInfo::irq_for_source` using its local ID.
pub fn take_rdif_audio_devices() -> crate::Result<Vec<(Box<dyn AudioDevice>, BindingInfo)>> {
    let devices = rdrive::get_list::<PlatformAudioDevice>();
    let mut taken = Vec::with_capacity(devices.len());
    // Acquire every discovered device before moving out any capability. A
    // lookup or lock error leaves the registry's audio ownership unchanged.
    let mut guards = Vec::with_capacity(devices.len());
    for device in &devices {
        guards.push(device.lock().map_err(|_| crate::Error::DeviceBusy)?);
    }
    for mut device in guards {
        taken.extend(device.take_registered());
    }
    Ok(taken)
}
