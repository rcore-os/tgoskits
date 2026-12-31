//! Network bindings transfer the device and its DMA domain as one unit.

use alloc::{boxed::Box, format};

use dma_api::DeviceDma;
use rd_net::{NetDevice, NetInterruptGate};
use rdrive::{DriverGeneric, probe::OnProbeError};

use crate::{
    BindingInfo, Error,
    registration::{BoundDevice, register_bound_device},
};

struct PlatformNetDevice {
    name: &'static str,
    info: BindingInfo,
    parts: Option<TakenNetDevice>,
}

/// A platform network device removed exactly once from the probe registry.
pub struct TakenNetDevice {
    /// Stable platform registration name.
    pub name: &'static str,
    /// Portable device to consume into queue/control parts.
    pub device: Box<dyn NetDevice>,
    /// DMA capability used to allocate queue buffer pools.
    pub dma: DeviceDma,
    /// Platform interrupt delivery retained through queue shutdown.
    pub interrupt_gate: Option<Box<dyn NetInterruptGate>>,
    /// Complete driver source-id to platform IRQ mapping.
    pub irq_sources: alloc::vec::Vec<crate::BindingIrqBinding>,
}

/// Transfer the registered NICs in discovery order. No registry guard
/// survives a call to the driver or the runtime.
pub fn take_net_devices() -> impl Iterator<Item = crate::Result<TakenNetDevice>> {
    rdrive::get_list::<PlatformNetDevice>()
        .into_iter()
        .map(|slot| {
            let mut slot = slot.lock().map_err(|_| Error::DeviceBusy)?;
            slot.parts.take().ok_or(Error::DeviceAlreadyTaken)
        })
}

impl DriverGeneric for PlatformNetDevice {
    fn name(&self) -> &str {
        self.name
    }
}

impl BoundDevice for PlatformNetDevice {
    fn binding_info(&self) -> &BindingInfo {
        &self.info
    }
}

/// Register one NIC using the same DMA capability bound during probe.
pub fn register_net<T>(
    plat_dev: rdrive::PlatformDevice,
    name: &'static str,
    dev: T,
    dma: DeviceDma,
    info: BindingInfo,
    interrupt_gate: Option<Box<dyn NetInterruptGate>>,
) -> Result<(), OnProbeError>
where
    T: NetDevice + 'static,
{
    if info.irq_sources().is_empty() {
        return Err(OnProbeError::other(format!(
            "network device {name} requires at least one IRQ binding"
        )));
    }
    register_bound_device(
        plat_dev,
        PlatformNetDevice {
            name,
            parts: Some(TakenNetDevice {
                name,
                device: Box::new(dev),
                dma,
                irq_sources: info.irq_sources().to_vec(),
                interrupt_gate,
            }),
            info,
        },
    );
    Ok(())
}
