//! PCI interrupt routing belongs to the control plane. Queue owners only
//! mask and rearm their local hardware after the platform routes are live.

use alloc::{boxed::Box, vec::Vec};

use rd_net::{DriverGeneric, NetControlEndpoint, NetDevice, NetDeviceParts, NetError, NetRxMode};

use crate::pci::PciIrqLease;

pub(crate) enum Interrupts {
    Msix {
        lease: PciIrqLease,
        sources: Vec<usize>,
    },
    #[cfg(feature = "virtio-net")]
    Intx(crate::pci::VirtioPciIntxControl),
}

pub(crate) struct RoutedNic<D> {
    pub dev: D,
    pub interrupts: Interrupts,
}

impl<D: NetDevice> DriverGeneric for RoutedNic<D> {
    fn name(&self) -> &str {
        self.dev.name()
    }
}

impl<D: NetDevice> NetDevice for RoutedNic<D> {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self { dev, interrupts } = *self;
        let mut parts = Box::new(dev).into_parts()?;
        parts.control = Box::new(RoutedControl {
            interrupts,
            inner: parts.control,
        });
        Ok(parts)
    }
}

struct RoutedControl {
    interrupts: Interrupts,
    inner: Box<dyn NetControlEndpoint>,
}

impl NetControlEndpoint for RoutedControl {
    fn activate_interrupts(&mut self) -> Result<(), NetError> {
        self.inner.activate_interrupts()?;
        match &mut self.interrupts {
            Interrupts::Msix { lease, sources } => {
                for &source in sources.iter() {
                    if !lease.try_enable_source(source) {
                        lease.disable();
                        return Err(NetError::IrqUnavailable);
                    }
                }
            }
            #[cfg(feature = "virtio-net")]
            Interrupts::Intx(gate) => gate.enable(),
        }
        Ok(())
    }

    fn mac_address(&mut self) -> Result<[u8; 6], NetError> {
        self.inner.mac_address()
    }

    fn set_rx_mode(&mut self, mode: NetRxMode) -> Result<(), NetError> {
        self.inner.set_rx_mode(mode)
    }
}
