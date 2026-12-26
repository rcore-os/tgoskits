//! MMIO frontend for a domain with fixed, prevalidated destinations.

use ax_sync::RawSpinLock;
use axdevice_base::{
    AccessWidth, BusKind, Device, DeviceAccess, DeviceContext, DeviceError, DeviceResult, Resource,
};

use crate::{Aplic, Msi};

const SIZE: u64 = 0x4000;

/// A virtual supervisor APLIC shared by guest MMIO and wired producers.
/// All MSI writes are serialized with register and input transitions.
pub struct AplicDevice<F> {
    base: u64,
    resources: [Resource; 1],
    domain: RawSpinLock<Aplic>,
    send: F,
}

impl<F: Fn(Msi)> AplicDevice<F> {
    /// The sink must accept every valid guest destination for the device's
    /// lifetime. It runs with IRQs masked and the domain locked, so it must
    /// neither block nor reenter the device. Map and pin files beforehand.
    pub fn new(base: u64, sources: usize, harts: usize, max_id: u32, send: F) -> Option<Self> {
        base.checked_add(SIZE)?;
        if base & 4095 != 0 {
            return None;
        }
        Some(Self {
            base,
            resources: [Resource::MmioRange { base, size: SIZE }],
            domain: RawSpinLock::new(Aplic::new(sources, harts, max_id)?),
            send,
        })
    }

    fn offset(&self, access: &DeviceAccess) -> DeviceResult<usize> {
        let addr = access.address();
        if access.bus() != BusKind::Mmio
            || addr & 3 != 0
            || !(self.base..self.base + SIZE).contains(&addr)
        {
            return Err(DeviceError::OutOfRange { addr });
        }
        if access.width() != AccessWidth::Dword {
            return Err(DeviceError::InvalidWidth {
                expected: AccessWidth::Dword,
                actual: access.width(),
            });
        }
        Ok((addr - self.base) as usize)
    }

    fn flush(&self, domain: &mut Aplic) {
        let Ok(()) = domain.deliver::<core::convert::Infallible>(|msi| {
            (self.send)(msi);
            Ok(())
        });
    }

    /// Drive a line and immediately post any resulting MSI.
    pub fn set_input(&self, source: usize, high: bool) -> bool {
        let mut domain = self.domain.lock_irqsave();
        if !domain.set_input(source, high) {
            return false;
        }
        self.flush(&mut domain);
        true
    }
}

impl<F: Fn(Msi) + Send + Sync> Device for AplicDevice<F> {
    fn name(&self) -> &str {
        "riscv-vaplic"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(&self, access: &DeviceAccess, _: &mut dyn DeviceContext) -> DeviceResult<u64> {
        let offset = self.offset(access)?;
        self.domain
            .lock_irqsave()
            .read(offset)
            .map(u64::from)
            .ok_or(DeviceError::Internal)
    }

    fn write(&self, access: &DeviceAccess, value: u64, _: &mut dyn DeviceContext) -> DeviceResult {
        let offset = self.offset(access)?;
        let mut domain = self.domain.lock_irqsave();
        if !domain.write(offset, value as u32) {
            return Err(DeviceError::Internal);
        }
        self.flush(&mut domain);
        Ok(())
    }
}
