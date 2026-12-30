//! Batch ownership, deferred completion and retirement of guest APLIC sources.
//! All state transitions run under the controller's IRQ-save lock. The
//! immutable route plan is prepared separately before taking that lock.

use alloc::vec::Vec;

use riscv_aia_driver::{AplicSource, MsiTarget, SourceMode};

use super::{AplicMsiRoutes, AplicState, SourceConfig, SourceState, source_mode};
use crate::irq::{IrqAffinity, IrqError};

pub(crate) struct GuestRoutePlan(Vec<(AplicSource, SourceConfig, MsiTarget)>);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum GuestSource {
    #[default]
    Free,
    Reserved,
    // No delivery was opened, but hardware has not yet confirmed that a
    // failed guest configuration was returned to Inactive.
    ResetPending,
    Active,
    Deferred,
    Retired {
        deferred: bool,
    },
}

impl AplicMsiRoutes<'_> {
    pub(crate) fn plan_guest(
        &self,
        sources: &[rdif_intc::IrqTranslation],
        target_cpu: usize,
    ) -> Result<GuestRoutePlan, IrqError> {
        if sources.len() > self.usable_sources {
            return Err(IrqError::InvalidIrq);
        }
        let affinity = IrqAffinity::Fixed(crate::irq::CpuId(target_cpu));
        let mut routes = Vec::new();
        routes
            .try_reserve_exact(sources.len())
            .map_err(|_| IrqError::NoMemory)?;
        for route in sources {
            if route.id.domain != self.domain {
                return Err(IrqError::InvalidIrq);
            }
            let source = self.checked_source(route.id.hwirq)?;
            let mode = source_mode(route.trigger.ok_or(IrqError::Unsupported)?)?;
            routes.push((
                source,
                SourceConfig { mode, affinity },
                self.target(source, affinity)?,
            ));
        }
        routes.sort_unstable_by_key(|(source, ..)| source.get());
        if routes.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(IrqError::InvalidIrq);
        }
        Ok(GuestRoutePlan(routes))
    }
}

fn guest_mmio_fence() {
    // SAFETY: orders software ownership publication and device accesses
    // without touching registers or changing privilege.
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack))
    };
}

impl AplicState<'_> {
    pub(crate) fn check_host(&self, source: AplicSource) -> Result<(), IrqError> {
        if self.owners[source.get() as usize] != GuestSource::Free {
            return Err(IrqError::Busy);
        }
        Ok(())
    }

    pub(crate) fn check_guest(&self, source: AplicSource) -> Result<(), IrqError> {
        self.check_host(source)?;
        if !matches!(
            self.sources[source.get() as usize],
            SourceState::Unconfigured(_)
        ) {
            return Err(IrqError::Busy);
        }
        Ok(())
    }

    pub(crate) fn reserve_guest<T>(
        &mut self,
        source: AplicSource,
        bind: impl FnOnce() -> Result<T, IrqError>,
    ) -> Result<T, IrqError> {
        self.check_guest(source)?;
        let slot = bind()?;
        self.owners[source.get() as usize] = GuestSource::Reserved;
        Ok(slot)
    }

    pub(crate) fn release_guest(
        &mut self,
        source: AplicSource,
        unbind: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<(), IrqError> {
        let owner = &mut self.owners[source.get() as usize];
        let next = match *owner {
            GuestSource::Reserved => GuestSource::Free,
            GuestSource::Retired { deferred: false } => *owner,
            _ => return Err(IrqError::Busy),
        };
        // Only the empty-slot check runs here. A deferred MSI must not
        // invalidate the lease needed to retry after the guest's late EOI.
        unbind()?;
        *owner = next;
        Ok(())
    }

    pub(crate) fn activate_guest(&mut self, plan: &GuestRoutePlan) -> Result<(), IrqError> {
        for &(source, ..) in &plan.0 {
            let index = source.get() as usize;
            if self.owners[index] != GuestSource::Reserved {
                return Err(IrqError::Busy);
            }
        }
        // Check all WARL writes while delivery remains masked. Keep the old
        // software configuration until the entire batch has been accepted.
        for (position, &(source, config, target)) in plan.0.iter().enumerate() {
            if let Err(error) = self.program(source, config, target) {
                // Even the failed source may have accepted SOURCECFG. Roll
                // the whole attempted prefix back and retain each failed
                // reset independently for the mandatory mask/drain pass.
                let mut cause = error;
                for &(source, ..) in plan.0[..=position].iter().rev() {
                    if let Err(rollback) = self.reset_guest(source) {
                        cause = rollback;
                    }
                }
                return Err(cause);
            }
        }
        for &(source, config, _) in &plan.0 {
            let index = source.get() as usize;
            self.owners[index] = GuestSource::Active;
            self.sources[index] = SourceState::Enabled(config);
        }
        guest_mmio_fence();
        for &(source, ..) in &plan.0 {
            self.registers
                .set_enabled(source, true)
                .expect("configured APLIC source");
        }
        guest_mmio_fence();
        Ok(())
    }

    fn reset_guest(&mut self, source: AplicSource) -> Result<(), IrqError> {
        let owner = &mut self.owners[source.get() as usize];
        *owner = GuestSource::ResetPending;
        self.registers
            .set_source_mode(source, SourceMode::Inactive)
            .map_err(|_| IrqError::Controller)?;
        *owner = GuestSource::Reserved;
        Ok(())
    }

    /// Consume an MSI already in flight when the guest source was masked.
    pub(crate) fn consume_masked_msi(&mut self, source: AplicSource) -> bool {
        let index = source.get() as usize;
        match self.owners[index] {
            GuestSource::Deferred => {
                // A claimed edge cannot be resampled. Restore the APLIC pending
                // bit while masked, coalescing with edges already latched there.
                // The same lock serializes this write with EOI and retirement.
                if !self.sources[index].config().mode.is_level() {
                    self.registers
                        .set_pending(source)
                        .expect("configured APLIC source");
                    guest_mmio_fence();
                }
                true
            }
            GuestSource::Retired { .. } => true,
            GuestSource::Free | GuestSource::Active => false,
            GuestSource::Reserved | GuestSource::ResetPending => true,
        }
    }

    pub(crate) fn defer_guest(&mut self, source: AplicSource) -> bool {
        let index = source.get() as usize;
        // claim_current filters MSIs received after retirement. A claim here
        // may already have left the IMSIC before stop acquired the lock.
        if let GuestSource::Retired { deferred } = &mut self.owners[index] {
            return !core::mem::replace(deferred, true);
        }
        if self.owners[index] != GuestSource::Active {
            return false;
        }
        self.disable(source);
        guest_mmio_fence();
        self.owners[index] = GuestSource::Deferred;
        true
    }

    pub(crate) fn finish_guest(&mut self, source: AplicSource) -> bool {
        let index = source.get() as usize;
        match self.owners[index] {
            GuestSource::Retired { deferred: true } => {
                self.owners[index] = GuestSource::Retired { deferred: false };
            }
            GuestSource::Deferred => {
                let config = self.sources[index].config();
                self.resample_level(source, config.mode)
                    .expect("configured APLIC source");
                self.owners[index] = GuestSource::Active;
                self.sources[index] = SourceState::Enabled(config);
                guest_mmio_fence();
                self.registers
                    .set_enabled(source, true)
                    .expect("configured APLIC source");
                guest_mmio_fence();
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn retire_guest(&mut self, source: AplicSource) -> Result<(), IrqError> {
        let index = source.get() as usize;
        let deferred = match self.owners[index] {
            GuestSource::Active => false,
            GuestSource::Deferred => true,
            GuestSource::ResetPending => return self.reset_guest(source),
            GuestSource::Reserved | GuestSource::Retired { .. } => return Ok(()),
            GuestSource::Free => return Err(IrqError::Busy),
        };
        self.disable(source);
        guest_mmio_fence();
        self.owners[index] = GuestSource::Retired { deferred };
        Ok(())
    }
}
