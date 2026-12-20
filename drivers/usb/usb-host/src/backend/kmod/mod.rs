use crate::{
    Mmio, USBHost,
    backend::kmod::hub::{HubId, HubInfo},
};

mod dwc;
mod dwc2;
mod ehci;
mod hub;
mod kcore;
/// Operating-system hooks required by the kernel-mode host controller backends.
pub mod osal;
pub(crate) mod queue;
mod transfer;
mod xhci;

use alloc::{boxed::Box, collections::btree_map::BTreeMap};

use dwc::Dwc;
pub use dwc::{
    DwcNewParams, DwcParams, NamedResetLine, ResetLine, UdphyParam, Usb2PhyParam,
    UsbPhyInterfaceMode, usb2phy::Usb2PhyPortId,
};
use dwc2::Dwc2;
pub use dwc2::{
    Dwc2FifoSizes, Dwc2HostParams, Dwc2NewParams, Dwc2Quirks, Dwc2TransferStats, Dwc2UtmiWidth,
};
use ehci::Ehci;
pub use ehci::EhciNewParams;
use kcore::*;
pub use osal::*;
use usb_if::Speed;
use xhci::Xhci;

use crate::err::*;

impl USBHost {
    /// Creates an xHCI-backed host from its register window, DMA context, and OS hooks.
    ///
    /// Returns an error if the controller wrapper cannot be constructed.
    pub fn new_xhci(
        mmio: Mmio,
        dma: dma_api::DeviceDma,
        kernel: &'static dyn KernelOp,
    ) -> Result<USBHost> {
        Ok(USBHost::new(Xhci::new(mmio, dma, kernel)?))
    }

    /// Creates a DWC3-backed host configured with controller, PHY, reset, and DMA parameters.
    ///
    /// Returns an error if the backend cannot be constructed.
    pub fn new_dwc(params: DwcNewParams<'_>) -> Result<USBHost> {
        Ok(USBHost::new(Dwc::new(params)?))
    }

    /// Creates a DWC2-backed host configured with controller, DMA, and runtime parameters.
    ///
    /// Returns an error if the requested DMA mask is unsupported or setup fails.
    pub fn new_dwc2(params: Dwc2NewParams) -> Result<USBHost> {
        Ok(USBHost::new(Dwc2::new(params)?))
    }

    /// Creates an EHCI-backed host from its register window, DMA context, and OS hooks.
    ///
    /// Returns an error if the backend cannot be constructed.
    pub fn new_ehci(params: EhciNewParams) -> Result<USBHost> {
        Ok(USBHost::new(Ehci::new(params)?))
    }

    pub(crate) fn new(backend: impl CoreOp) -> Self {
        let b = Core::new(backend);
        Self {
            backend: Box::new(b),
            initialized: false,
        }
    }
}

/// Addressing and topology context used to create a device attached to a hub port.
pub struct DeviceAddressInfo {
    /// Root-hub port identifier on the path to this device.
    pub root_port_id: u8,
    /// Immediate parent hub, or `None` when the device is attached to the root hub.
    pub parent_hub: Option<HubId>,
    /// Negotiated link speed of the downstream port.
    pub port_speed: Speed,
    /// Downstream port number on the parent hub or root hub.
    pub port_id: u8,
    /// Hub information snapshot used to resolve the device's topology path.
    pub infos: BTreeMap<HubId, HubInfo>,
}
