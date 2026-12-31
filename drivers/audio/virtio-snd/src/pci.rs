//! Sound-specific configuration ownership for the shared PCI transport.

pub(crate) use ax_virtio_pci::PciIsr;
use ax_virtio_pci::{Error as PciError, Pci as Transport};
use mmio_api::{MapError, Mmio, MmioAddr};
use rdif_audio::Error;
use virtio_drivers::transport::{
    DeviceType, InterruptStatus,
    pci::bus::{Command, PciRoot},
};

use crate::{ConfigurationAccess, DeviceFunction, transport::InterruptSource};

impl InterruptSource for PciIsr {
    fn ack(&mut self) -> InterruptStatus {
        PciIsr::ack(self)
    }
}

pub(crate) struct Pci<C: ConfigurationAccess> {
    config: PciRoot<C>,
    bdf: DeviceFunction,
    pub(crate) transport: Transport,
}

impl<C: ConfigurationAccess> Pci<C> {
    /// # Safety
    /// The caller owns the function and supplies the BARs and mappings as
    /// required by `ax_virtio_pci::Pci::new`.
    pub(crate) unsafe fn new(
        config: C,
        bdf: DeviceFunction,
        bars: [Option<(u64, u64)>; 6],
        map: impl FnMut(MmioAddr, usize) -> Result<Mmio, MapError>,
    ) -> Result<(Self, PciIsr), Error> {
        // SAFETY: The caller supplies the exclusively owned, quiescent function.
        let mut transport = unsafe { Transport::new(DeviceType::Sound, &config, bdf, bars, map) }
            .map_err(|error| match error {
            PciError::Unsupported => Error::Unsupported,
            PciError::BadState => Error::BadState,
            PciError::Busy => Error::Busy,
            PciError::NoMemory => Error::NoMemory,
            PciError::Device => Error::Device,
        })?;
        let isr = transport.take_isr().ok_or(Error::Device)?;
        Ok((
            Self {
                config: PciRoot::new(config),
                bdf,
                transport,
            },
            isr,
        ))
    }

    pub(crate) fn set_intx_mask(&mut self, masked: bool) -> Result<(), Error> {
        let (_, mut command) = self.config.get_status_command(self.bdf);
        command.set(Command::INTERRUPT_DISABLE, masked);
        self.config.set_command(self.bdf, command);
        let (_, command) = self.config.get_status_command(self.bdf);
        if command.contains(Command::INTERRUPT_DISABLE) != masked {
            return Err(Error::Device);
        }
        Ok(())
    }

    pub(crate) fn enable_bus_master(&mut self) -> Result<(), Error> {
        let (_, command) = self.config.get_status_command(self.bdf);
        self.config
            .set_command(self.bdf, command | Command::BUS_MASTER);
        let (_, command) = self.config.get_status_command(self.bdf);
        if !command.contains(Command::BUS_MASTER) {
            return Err(Error::Device);
        }
        Ok(())
    }
}
