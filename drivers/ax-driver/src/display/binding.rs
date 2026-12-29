use alloc::{boxed::Box, string::String, vec::Vec};
use core::num::NonZeroUsize;

use dma_api::{DeviceDma, DmaMapping};
use rdif_display::transaction;
use rdrive::DriverGeneric;
use virtio_gpu::render::{GpuIrqEndpoint, RenderDevice};

use crate::{
    BindingInfo, BindingIrq, Error,
    registration::{BoundDevice, TakeRegistered, register_bound_device, take_registered_device},
};

/// A registered graphics owner exposes each capability separately. The
/// owner, not a pair of independently registered drivers, serializes access
/// to any shared transport and resource storage.
pub trait GraphicsOwner: DriverGeneric {
    fn gpu(&mut self) -> Option<&mut dyn RenderDevice> {
        None
    }

    /// Take the hard-IRQ endpoint independently of rendering support.
    fn take_irq_endpoint(&mut self) -> Option<Box<dyn GpuIrqEndpoint>> {
        None
    }

    /// Select the native display interface before creating any GPU resources.
    fn select_native_display(&mut self) -> Result<(), transaction::DisplayError> {
        Err(transaction::DisplayError::Unsupported)
    }

    /// The already-selected native interface; this does not switch modes.
    fn native_display(&mut self) -> Option<&mut dyn transaction::DisplayController> {
        None
    }

    /// Create a display view of a resource owned by this same registration.
    fn render_image_view(
        &mut self,
        _buffer: virtio_gpu::render::BufferHandle,
        _layout: &transaction::ImageLayout,
    ) -> Result<transaction::DisplayImageId, transaction::DisplayError> {
        Err(transaction::DisplayError::Unsupported)
    }

    /// Whether display service needs a timer even in the absence of an IRQ.
    fn native_display_work_pending(&self) -> bool {
        false
    }

    /// Allocate storage in this owner's display DMA scope.
    fn allocate_display_mapping(
        &self,
        _len: NonZeroUsize,
        _align: usize,
    ) -> Result<DmaMapping, transaction::DisplayError> {
        Err(transaction::DisplayError::Unsupported)
    }

    /// Import a shared byte mapping into this display's DMA scope.
    ///
    /// # Safety
    /// The entire mapping must be accessible to this exact owner and its
    /// cache policy must match every CPU alias, without streaming sync.
    unsafe fn import_display_mapping(
        &self,
        _backing: DmaMapping,
    ) -> Result<DmaMapping, transaction::DisplayError> {
        Err(transaction::DisplayError::Unsupported)
    }

    /// Stop the selected display generation. Drive its service until stopped.
    fn request_native_display_stop(&mut self) {}

    /// Whole-device stop confirmation, distinct from operation failure.
    fn native_display_stopped(&self) -> bool {
        false
    }

    /// Arm the endpoint only after its platform interrupt action is enabled.
    /// Devices whose transport has no separate mask need no transition here.
    fn enable_irq_source(&mut self) {}

    /// Closes admission and makes a bounded, task-context stop attempt.
    /// Returns true only when the device can no longer access its DMA
    /// mappings. On false, keep the owner and backing alive and retry.
    /// A stopped owner cannot be restarted through this interface.
    fn try_stop_dma(&mut self) -> bool;
}

pub struct PlatformGpuDevice {
    name: String,
    info: BindingInfo,
    registration: Option<TakenGpuDevice>,
}

impl PlatformGpuDevice {
    fn new(device: Box<dyn GraphicsOwner>, dma: DeviceDma, info: BindingInfo) -> Self {
        Self {
            name: device.name().into(),
            registration: Some(TakenGpuDevice {
                device,
                dma,
                irq: info.irq_cloned(),
            }),
            info,
        }
    }

    pub fn binding_info(&self) -> &BindingInfo {
        &self.info
    }

    pub fn irq_num(&self) -> Option<usize> {
        self.info.irq_num()
    }

    pub fn irq_cloned(&self) -> Option<BindingIrq> {
        self.info.irq_cloned()
    }
}

impl DriverGeneric for PlatformGpuDevice {
    fn name(&self) -> &str {
        &self.name
    }
}

impl BoundDevice for PlatformGpuDevice {
    fn binding_info(&self) -> &BindingInfo {
        &self.info
    }
}

pub struct TakenGpuDevice {
    pub device: Box<dyn GraphicsOwner>,
    pub dma: DeviceDma,
    pub irq: Option<BindingIrq>,
}

impl TakeRegistered for PlatformGpuDevice {
    type Output = TakenGpuDevice;

    fn take_registered(&mut self) -> Option<Self::Output> {
        self.registration.take()
    }
}

pub trait PlatformDeviceGraphics {
    fn register_graphics(
        self,
        owner: impl GraphicsOwner + 'static,
        dma: DeviceDma,
        info: BindingInfo,
    ) -> Option<usize>;
}

impl PlatformDeviceGraphics for rdrive::PlatformDevice {
    fn register_graphics(
        self,
        owner: impl GraphicsOwner + 'static,
        dma: DeviceDma,
        info: BindingInfo,
    ) -> Option<usize> {
        register_bound_device(self, PlatformGpuDevice::new(Box::new(owner), dma, info))
    }
}

pub fn take_gpu_devices() -> crate::Result<Vec<TakenGpuDevice>> {
    let mut devices = Vec::new();
    for device in rdrive::get_list::<PlatformGpuDevice>() {
        devices.push(take_registered_device(device).ok_or(Error::DeviceUnavailable)?);
    }
    Ok(devices)
}

impl GraphicsOwner for simple_display::FixedOutput {
    fn select_native_display(&mut self) -> Result<(), transaction::DisplayError> {
        Ok(())
    }
    fn native_display(&mut self) -> Option<&mut dyn transaction::DisplayController> {
        Some(self)
    }
    fn native_display_work_pending(&self) -> bool {
        self.pending()
    }
    fn request_native_display_stop(&mut self) {
        self.stop()
    }
    fn native_display_stopped(&self) -> bool {
        self.stopped()
    }
    fn try_stop_dma(&mut self) -> bool {
        self.stop();
        true
    }
}
