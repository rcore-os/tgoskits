//! Architecture-neutral PCI configuration and memory-aperture frontends.

use alloc::{boxed::Box, sync::Arc};

use axdevice_base::*;

use super::{ConfigOffset, PciBdf, PciRootBinding, PciSegment, all_ones};
use crate::{DeviceLifecycle, DeviceManagerResult, DeviceWriteOutcome, PciError, PciResult};

const ECAM_BUS_SIZE: u64 = 1 << 20;
const ECAM_MAX_SIZE: u64 = 256 * ECAM_BUS_SIZE;

/// MMIO ECAM frontend for one PCI root.
pub struct PciEcamConfigFrontend {
    base: u64,
    size: u64,
    binding: Arc<PciRootBinding>,
    resources: Box<[Resource]>,
}

impl PciEcamConfigFrontend {
    /// Creates an ECAM frontend over a bus-zero-based, graph-resolved window.
    pub fn try_new(base: u64, size: u64, binding: Arc<PciRootBinding>) -> PciResult<Self> {
        if !base.is_multiple_of(ECAM_BUS_SIZE) {
            return Err(PciError::InvalidHostAperture {
                detail: "ECAM base is not aligned to one bus window",
            });
        }
        if size == 0 || size > ECAM_MAX_SIZE || !size.is_multiple_of(ECAM_BUS_SIZE) {
            return Err(PciError::InvalidHostAperture {
                detail: "ECAM size must contain between 1 and 256 complete bus windows",
            });
        }
        base.checked_add(size)
            .ok_or(PciError::InvalidHostAperture {
                detail: "ECAM address range overflows u64",
            })?;
        Ok(Self {
            base,
            size,
            binding,
            resources: alloc::vec![Resource::MmioRange { base, size }].into_boxed_slice(),
        })
    }

    fn selection(&self, access: &DeviceAccess) -> DeviceResult<(PciBdf, ConfigOffset)> {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let offset = access
            .address()
            .checked_sub(self.base)
            .filter(|offset| *offset < self.size)
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })?;
        offset
            .checked_add(access.width().size() as u64)
            .filter(|end| *end <= self.size)
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })?;
        let function_offset = (offset & 0xfff) as u16;
        let bdf = PciBdf::new(
            PciSegment::new(0),
            (offset >> 20) as u8,
            ((offset >> 15) & 0x1f) as u8,
            ((offset >> 12) & 0x7) as u8,
        )
        .map_err(pci_access_error)?;
        let register = ConfigOffset::new(function_offset).map_err(pci_access_error)?;
        Ok((bdf, register))
    }

    /// Dispatches one config write and returns the transition it owns.
    ///
    /// Only the sealed device runtime calls this, when it selected this frontend
    /// for the access. A caller outside this crate has no dispatch identity to
    /// hand an owned transition to, so neither a selection nor a root
    /// preparation exists for it. It performs the same selection, uses the same
    /// authenticated `DeviceContext`, and returns what the root prepared:
    /// [`DeviceWriteOutcome::OwnedConfig`] when an endpoint handed the
    /// transition to the VM control owner, and [`DeviceWriteOutcome::Complete`]
    /// when the write needed no such handoff.
    ///
    /// # Errors
    ///
    /// Returns the same errors [`Device::write`] returns for an ordinary
    /// device: a rejected access selector or a refused configuration write.
    pub(crate) fn write_owned(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult<DeviceWriteOutcome> {
        let (bdf, register) = self.selection(access)?;
        match self.binding.write_config_with_context_owned(
            bdf,
            register,
            access.width(),
            value,
            context,
        )? {
            Some(pending) => Ok(DeviceWriteOutcome::OwnedConfig(pending)),
            None => Ok(DeviceWriteOutcome::Complete),
        }
    }
}

impl Device for PciEcamConfigFrontend {
    fn name(&self) -> &str {
        "pci-ecam-config"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(&self, access: &DeviceAccess, context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        let (bdf, register) = self.selection(access)?;
        self.binding
            .read_config_with_context(bdf, register, access.width(), context)
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        match self.write_owned(access, value, context)? {
            DeviceWriteOutcome::Complete => Ok(()),
            // A generic device write has no caller to return an owned
            // transition to. Publishing it here would hand the guest an effect
            // the VM control owner never proved, so the shape fails closed.
            DeviceWriteOutcome::OwnedConfig(pending) => Err(DeviceError::InvalidState {
                operation: "write PCI ECAM configuration",
                detail: alloc::format!(
                    "function {} hands this transition to the VM control owner, which a generic \
                     device write cannot carry",
                    pending.bdf()
                ),
            }),
            DeviceWriteOutcome::Unmapped => Err(DeviceError::InvalidState {
                operation: "write PCI ECAM configuration",
                detail: "a selected ECAM frontend cannot report an unowned address".into(),
            }),
        }
    }
}

/// Single top-level MMIO device owning a PCI root's complete memory aperture.
pub struct PciMemoryApertureDevice {
    binding: Arc<PciRootBinding>,
    resources: Box<[Resource]>,
}

impl PciMemoryApertureDevice {
    /// Creates the aperture adapter from the graph-resolved range.
    pub fn new(base: u64, size: u64, binding: Arc<PciRootBinding>) -> Self {
        Self {
            binding,
            resources: alloc::vec![Resource::MmioRange { base, size }].into_boxed_slice(),
        }
    }
}

impl Device for PciMemoryApertureDevice {
    fn name(&self) -> &str {
        "pci-memory-aperture"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(&self, access: &DeviceAccess, context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        match self
            .binding
            .read_bar_with_context(access.address(), access.width(), context)
        {
            Err(DeviceError::NotFound) => Ok(all_ones(access.width().size())),
            result => result,
        }
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        match self
            .binding
            .write_bar_with_context(access.address(), access.width(), value, context)
        {
            Err(DeviceError::NotFound) => Ok(()),
            result => result,
        }
    }
}

/// Lifecycle adapter restoring the PCI root and all bound endpoint state.
pub struct PciRootLifecycle(Arc<PciRootBinding>);

impl PciRootLifecycle {
    /// Creates a lifecycle adapter for one generic PCI root.
    pub const fn new(binding: Arc<PciRootBinding>) -> Self {
        Self(binding)
    }
}

impl DeviceLifecycle for PciRootLifecycle {
    fn reset(&self) -> DeviceManagerResult {
        self.0.reset_lifecycle()
    }

    fn suspend(&self) -> DeviceManagerResult {
        self.0.suspend_lifecycle()
    }

    fn resume(&self) -> DeviceManagerResult {
        self.0.resume_lifecycle()
    }

    fn stop(&self) -> DeviceManagerResult {
        self.0.stop_lifecycle()
    }
}

fn pci_access_error(error: super::PciError) -> DeviceError {
    DeviceError::InvalidInput {
        operation: "access PCI ECAM configuration",
        detail: alloc::format!("{error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DeviceNodeId, PciClass, PciEndpointIdentity, PciFunctionSpec, PciRootState,
        PciTopologyBuilder, ResourceRequest,
    };

    const ECAM_BASE: u64 = 0x2000_0000;
    const ECAM_SIZE: u64 = 0x0800_0000;

    fn frontend() -> PciEcamConfigFrontend {
        let mut topology = PciTopologyBuilder::new();
        let endpoint = PciFunctionSpec::new(
            DeviceNodeId::new("endpoint").unwrap(),
            PciEndpointIdentity::new(0x1af4, 0x1042, PciClass::new(1, 0x80, 0)),
        )
        .with_platform_config_byte(ConfigOffset::new(0x104).unwrap(), 0x5a, 0xff)
        .unwrap()
        .with_bdf(ResourceRequest::Fixed(
            PciBdf::new(PciSegment::new(0), 0, 3, 0).unwrap(),
        ));
        topology.add_function(endpoint).unwrap();
        let topology = Arc::new(topology.resolve(0x4000_0000..0x8000_0000).unwrap());
        let root = Arc::new(PciRootState::new(topology));
        let binding = Arc::new(PciRootBinding::new(
            DeviceNodeId::new("pci-host").unwrap(),
            root,
        ));
        PciEcamConfigFrontend::try_new(ECAM_BASE, ECAM_SIZE, binding).unwrap()
    }

    fn access(address: u64, width: AccessWidth) -> DeviceAccess {
        DeviceAccess::new(DeviceVcpuId::new(0), BusKind::Mmio, address, width)
    }

    #[test]
    fn ecam_dispatches_extended_offsets_through_the_shared_config_image() {
        let frontend = frontend();
        let mut context = NoopDeviceContext::new(DeviceId::new(0));
        assert_eq!(
            frontend
                .read(
                    &access(ECAM_BASE + (3 << 15), AccessWidth::Dword),
                    &mut context
                )
                .unwrap(),
            0x1042_1af4
        );
        assert_eq!(
            frontend
                .read(
                    &access(ECAM_BASE + (3 << 15) + 0x100, AccessWidth::Dword),
                    &mut context,
                )
                .unwrap(),
            0
        );
        assert_eq!(
            frontend
                .read(
                    &access(ECAM_BASE + (3 << 15) + 0x104, AccessWidth::Byte),
                    &mut context,
                )
                .unwrap(),
            0x5a
        );
        frontend
            .write(
                &access(ECAM_BASE + (3 << 15) + 0x104, AccessWidth::Byte),
                0xa5,
                &mut context,
            )
            .unwrap();
        assert_eq!(
            frontend
                .read(
                    &access(ECAM_BASE + (3 << 15) + 0x104, AccessWidth::Byte),
                    &mut context,
                )
                .unwrap(),
            0xa5
        );
        assert_eq!(
            frontend
                .read(
                    &access(ECAM_BASE + (3 << 15) + 0xfff, AccessWidth::Byte),
                    &mut context,
                )
                .unwrap(),
            0
        );
        assert_eq!(
            frontend
                .read(
                    &access(ECAM_BASE + (4 << 15), AccessWidth::Word),
                    &mut context
                )
                .unwrap(),
            u16::MAX as u64
        );
    }

    #[test]
    fn ecam_rejects_windows_that_cannot_be_decoded_without_aliasing() {
        let binding = frontend().binding;
        for (base, size) in [
            (ECAM_BASE + 1, ECAM_SIZE),
            (ECAM_BASE, 0),
            (ECAM_BASE, ECAM_BUS_SIZE + 1),
            (ECAM_BASE, ECAM_MAX_SIZE + ECAM_BUS_SIZE),
            (u64::MAX - ECAM_BUS_SIZE + 1, ECAM_BUS_SIZE),
        ] {
            assert!(matches!(
                PciEcamConfigFrontend::try_new(base, size, binding.clone()),
                Err(PciError::InvalidHostAperture { .. })
            ));
        }
    }
}
