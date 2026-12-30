//! PCI interrupt routing belongs to the control plane. Queue owners only
//! mask and rearm their local hardware after the platform routes are live.

use alloc::vec::Vec;

use rd_net::{NetError, NetInterruptGate};

use crate::pci::PciIrqLease;

pub(crate) enum Interrupts {
    Msix {
        lease: PciIrqLease,
        sources: Vec<usize>,
    },
    #[cfg(feature = "virtio-net")]
    Intx(crate::pci::VirtioPciIntxControl),
}

impl Interrupts {
    pub(crate) fn msix(lease: PciIrqLease, binding: &crate::BindingInfo) -> Self {
        let sources = binding
            .irq_sources()
            .iter()
            .map(|source| source.source_id)
            .collect();
        Self::Msix { lease, sources }
    }
}

impl NetInterruptGate for Interrupts {
    fn enable(&mut self) -> Result<(), NetError> {
        match self {
            Self::Msix { lease, sources } => {
                for &source in sources.iter() {
                    if !lease.try_enable_source(source) {
                        lease.disable();
                        return Err(NetError::IrqUnavailable);
                    }
                }
            }
            #[cfg(feature = "virtio-net")]
            Self::Intx(gate) => gate.enable(),
        }
        Ok(())
    }

    fn disable(&mut self) {
        match self {
            Self::Msix { lease, .. } => lease.disable(),
            #[cfg(feature = "virtio-net")]
            Self::Intx(gate) => gate.disable(),
        }
    }
}
