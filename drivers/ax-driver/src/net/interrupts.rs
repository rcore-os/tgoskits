//! PCI interrupt routing belongs to the control plane. Queue owners only
//! mask and rearm their local hardware after the platform routes are live.

use alloc::vec::Vec;

use rd_net::{NetError, NetInterruptGate};

use crate::pci::PciIrqLease;

/// The binding lists live vectors only. Reserved table holes remain masked.
pub(crate) struct NetMsix {
    lease: PciIrqLease,
    sources: Vec<usize>,
}

impl NetMsix {
    pub(crate) fn new(lease: PciIrqLease, binding: &crate::BindingInfo) -> Self {
        let sources = binding
            .irq_sources()
            .iter()
            .map(|source| source.source_id)
            .collect();
        Self { lease, sources }
    }
}

impl NetInterruptGate for NetMsix {
    fn enable(&mut self) -> Result<(), NetError> {
        for &source in &self.sources {
            if !self.lease.try_enable_source(source) {
                // The coordinator fences this gate too on partial startup.
                return Err(NetError::IrqUnavailable);
            }
        }
        Ok(())
    }

    fn disable(&mut self) -> Result<(), NetError> {
        self.lease
            .disable_checked()
            .then_some(())
            .ok_or(NetError::IrqUnavailable)
    }
}
