//! CPU translation and committed device state for one PLIC.

use core::{num::NonZeroU32, slice};

use ax_riscv_plic::{IrqSaveLock, PlicContextId, PlicError, PlicPort};
use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};

use crate::irq::{IrqAffinity, IrqError, endpoint::CpuEndpoints};

pub(crate) struct Gate(pub(crate) RawSpinLock<()>);

impl IrqSaveLock for Gate {
    type Guard<'a> = RawSpinLockIrqSaveGuard<'a, ()>;

    fn lock_irqsave(&self) -> Self::Guard<'_> {
        self.0.lock_irqsave()
    }

    fn lock_irqsave_nested(&self) -> Self::Guard<'_> {
        self.0.lock_irqsave_nested(1)
    }
}

// Host actions are counted by the IRQ registry. This state records only
// controller use that outlives an action and blocks direct host writes.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Owner {
    #[default]
    Free,
    Host,
    #[cfg(any(test, target_arch = "riscv64"))]
    Reserved,
    #[cfg(any(test, target_arch = "riscv64"))]
    Activating,
    #[cfg(any(test, target_arch = "riscv64"))]
    Guest(rdif_intc::GuestIrqUse),
    #[cfg(any(test, target_arch = "riscv64"))]
    Retired,
}

/// Hardware selection accepted by the device. Logical policy stays with the
/// IRQ registry. A masked line keeps its target for the next explicit enable.
#[derive(Clone, Copy, Default)]
pub(crate) struct SourceConfig {
    owner: Owner,
    target: Option<PlicContextId>,
    enabled: bool,
}

impl SourceConfig {
    pub(crate) fn check_host(&self) -> Result<(), IrqError> {
        match self.owner {
            Owner::Free | Owner::Host => Ok(()),
            #[cfg(any(test, target_arch = "riscv64"))]
            _ => Err(IrqError::Busy),
        }
    }

    pub(crate) fn configure_host(&mut self) -> Result<(), IrqError> {
        self.check_host()?;
        self.owner = Owner::Host;
        Ok(())
    }

    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn check_guest(&self) -> Result<(), IrqError> {
        if self.owner != Owner::Free {
            return Err(IrqError::Busy);
        }
        Ok(())
    }

    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn reserve_guest<T>(
        &mut self,
        bind: impl FnOnce() -> Result<T, IrqError>,
    ) -> Result<T, IrqError> {
        self.check_guest()?;
        let slot = bind()?;
        self.owner = Owner::Reserved;
        Ok(slot)
    }

    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn check_reserved(&self) -> Result<(), IrqError> {
        if self.owner == Owner::Reserved {
            Ok(())
        } else {
            Err(IrqError::Busy)
        }
    }

    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn release_guest(
        &mut self,
        unbind: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<(), IrqError> {
        let next = match self.owner {
            Owner::Reserved => Owner::Free,
            Owner::Retired => Owner::Retired,
            _ => return Err(IrqError::Busy),
        };
        unbind()?;
        self.owner = next;
        Ok(())
    }

    // Do not overwrite the inactive host selection. During the lease the
    // actual receiver is the one reserved by the registry and committed
    // below. A failed write may have reached the device and needs a mask.
    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn activate_guest(
        &mut self,
        port: &PlicPort<Gate>,
        source: NonZeroU32,
        target: PlicContextId,
    ) -> Result<(), IrqError> {
        self.check_reserved()?;
        self.owner = Owner::Activating;
        port.configure_source(source, &[target])
            .map_err(controller_error)
    }

    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn commit_guest(&mut self, usage: rdif_intc::GuestIrqUse) {
        debug_assert!(self.owner == Owner::Activating);
        self.owner = Owner::Guest(usage);
    }

    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn mask_guest(
        &mut self,
        port: &PlicPort<Gate>,
        source: NonZeroU32,
    ) -> Result<(), IrqError> {
        let next = match self.owner {
            Owner::Reserved | Owner::Retired => return Ok(()),
            Owner::Activating | Owner::Guest(rdif_intc::GuestIrqUse::InterruptOnly) => {
                Owner::Reserved
            }
            Owner::Guest(rdif_intc::GuestIrqUse::AssignedDevice) => Owner::Retired,
            _ => return Err(IrqError::Busy),
        };
        port.disable_source(source).map_err(controller_error)?;
        self.owner = next;
        Ok(())
    }

    pub(crate) fn snapshot(
        &self,
        contexts: &CpuEndpoints<PlicContextId>,
    ) -> Result<crate::irq::IrqLineState, IrqError> {
        self.check_host()?;
        let affinity = match self.target {
            None => IrqAffinity::Any,
            Some(target) => {
                let (cpu, _) = contexts
                    .iter()
                    .find(|(_, context)| **context == target)
                    .ok_or(IrqError::Controller)?;
                IrqAffinity::Fixed(crate::irq::CpuId(cpu))
            }
        };
        Ok(crate::irq::IrqLineState {
            affinity,
            enabled: self.enabled,
        })
    }

    pub(crate) fn set_affinity(
        &mut self,
        port: &PlicPort<Gate>,
        source: NonZeroU32,
        contexts: &CpuEndpoints<PlicContextId>,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        self.check_host()?;
        let target = match affinity {
            IrqAffinity::Any if contexts.has_bound() => None,
            IrqAffinity::Any => return Err(IrqError::Controller),
            IrqAffinity::Fixed(cpu) => Some(*contexts.get(cpu.0).ok_or(IrqError::InvalidCpu)?),
        };
        let next = Self { target, ..*self };
        if self.enabled {
            port.configure_source(source, next.targets(port))
        } else {
            port.validate_configuration(source, next.targets(port))
                .and_then(|()| port.retry_completion(source))
        }
        .map_err(controller_error)?;
        *self = next;
        Ok(())
    }

    pub(crate) fn set_enabled(
        &mut self,
        port: &PlicPort<Gate>,
        source: NonZeroU32,
        enabled: bool,
    ) -> Result<(), IrqError> {
        self.check_host()?;
        if enabled {
            port.configure_source(source, self.targets(port))
                .map_err(controller_error)?;
            self.owner = Owner::Host;
        } else {
            port.disable_source(source).map_err(controller_error)?;
        }
        self.enabled = enabled;
        Ok(())
    }

    fn targets<'a>(&'a self, port: &'a PlicPort<Gate>) -> &'a [PlicContextId] {
        self.target
            .as_ref()
            .map_or(port.contexts(), slice::from_ref)
    }
}

fn controller_error(error: PlicError) -> IrqError {
    match error {
        PlicError::InvalidSource => IrqError::InvalidIrq,
        _ => IrqError::Controller,
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;

    use ax_riscv_plic::Plic;
    use irq_framework::CpuId;

    use super::*;
    use crate::irq::endpoint::CpuEndpointsBuilder;

    fn contexts() -> CpuEndpoints<PlicContextId> {
        let mut builder = CpuEndpointsBuilder::new(3);
        builder.bind(0, PlicContextId::new(2).unwrap()).unwrap();
        builder.bind(2, PlicContextId::new(0).unwrap()).unwrap();
        builder.freeze()
    }

    #[test]
    fn masked_affinity_selects_only_the_bound_context_on_enable() {
        let contexts = contexts();
        assert_eq!(
            contexts
                .bound_cpus()
                .unwrap()
                .iter()
                .collect::<alloc::vec::Vec<_>>(),
            [CpuId(0), CpuId(2)]
        );
        let source = NonZeroU32::new(1).unwrap();
        let mut state = SourceConfig::default();
        let mut registers = vec![0u32; 0x20_2008 / 4];
        with_port(&mut registers, &contexts, |port| {
            state
                .set_affinity(port, source, &contexts, IrqAffinity::Fixed(CpuId(0)))
                .unwrap();
            assert_eq!(
                state.set_affinity(port, source, &contexts, IrqAffinity::Fixed(CpuId(1))),
                Err(IrqError::InvalidCpu)
            );
        });
        assert_eq!(
            state.snapshot(&contexts),
            Ok(crate::irq::IrqLineState {
                affinity: IrqAffinity::Fixed(CpuId(0)),
                enabled: false,
            })
        );
        assert_eq!(registers[1], 0);
        assert_eq!(registers[0x2100 / 4], 0);
        with_port(&mut registers, &contexts, |port| {
            state.set_enabled(port, source, true).unwrap();
            assert_eq!(
                state.set_affinity(port, source, &contexts, IrqAffinity::Fixed(CpuId(1))),
                Err(IrqError::InvalidCpu)
            );
            state.set_enabled(port, source, false).unwrap();
            state.set_enabled(port, source, true).unwrap();
        });
        assert_eq!(registers[0x2000 / 4], 0);
        assert_eq!(registers[0x2100 / 4], 2);
    }

    #[test]
    fn failed_writes_leave_the_committed_target_and_enable_state_intact() {
        let contexts = contexts();
        let source = NonZeroU32::new(1).unwrap();
        let invalid = NonZeroU32::new(2).unwrap();
        let mut registers = vec![0u32; 0x20_2008 / 4];
        with_port(&mut registers, &contexts, |port| {
            let mut state = SourceConfig::default();
            let fixed = IrqAffinity::Fixed(CpuId(2));
            assert_eq!(
                state.set_affinity(port, invalid, &contexts, fixed),
                Err(IrqError::InvalidIrq)
            );
            assert_eq!(
                state.set_enabled(port, invalid, true),
                Err(IrqError::InvalidIrq)
            );
            assert!(!state.enabled);
            state.set_enabled(port, source, true).unwrap();
            assert_eq!(
                state.set_affinity(port, invalid, &contexts, fixed),
                Err(IrqError::InvalidIrq)
            );
            assert_eq!(
                state.set_enabled(port, invalid, false),
                Err(IrqError::InvalidIrq)
            );
            assert!(state.enabled);
            assert_eq!(
                state.snapshot(&contexts),
                Ok(crate::irq::IrqLineState {
                    affinity: IrqAffinity::Any,
                    enabled: true,
                })
            );
        });
        assert_eq!(registers[0x2000 / 4], 2);
        assert_eq!(registers[0x2100 / 4], 2);
    }

    #[test]
    fn a_drained_lease_restores_only_interrupt_only_routes() {
        use rdif_intc::GuestIrqUse;

        let contexts = contexts();
        let source = NonZeroU32::new(1).unwrap();
        let target = *contexts.get(2).unwrap();
        let mut registers = vec![0u32; 0x20_2008 / 4];
        with_port(&mut registers, &contexts, |port| {
            let mut state = SourceConfig::default();
            state
                .set_affinity(port, source, &contexts, IrqAffinity::Fixed(CpuId(0)))
                .unwrap();
            let old = state.snapshot(&contexts).unwrap();
            assert_eq!(
                state.reserve_guest(|| Err::<(), _>(IrqError::NoMemory)),
                Err(IrqError::NoMemory)
            );
            assert_eq!(state.snapshot(&contexts), Ok(old));
            // An uncommitted prefix of a failed group must be reversible.
            state.reserve_guest(|| Ok(())).unwrap();
            state.activate_guest(port, source, target).unwrap();
            assert_eq!(
                state.release_guest(|| panic!("not masked")),
                Err(IrqError::Busy)
            );
            state.mask_guest(port, source).unwrap();
            state.release_guest(|| Ok(())).unwrap();
            assert_eq!(state.snapshot(&contexts), Ok(old));

            for usage in [GuestIrqUse::InterruptOnly, GuestIrqUse::AssignedDevice] {
                state.reserve_guest(|| Ok(())).unwrap();
                assert_eq!(state.configure_host(), Err(IrqError::Busy));
                state.activate_guest(port, source, target).unwrap();
                state.commit_guest(usage);
                assert_eq!(state.set_enabled(port, source, false), Err(IrqError::Busy));
                state.mask_guest(port, source).unwrap();
                assert_eq!(
                    state.release_guest(|| Err(IrqError::Busy)),
                    Err(IrqError::Busy)
                );
                assert_eq!(state.snapshot(&contexts), Err(IrqError::Busy));
                state.release_guest(|| Ok(())).unwrap();
                if usage == GuestIrqUse::InterruptOnly {
                    assert_eq!(state.snapshot(&contexts), Ok(old));
                }
            }
            assert_eq!(
                state.reserve_guest::<()>(|| panic!("retired source")),
                Err(IrqError::Busy)
            );
            assert_eq!(state.set_enabled(port, source, true), Err(IrqError::Busy));
        });
        assert_eq!(registers[0x2000 / 4], 0);
        assert_eq!(registers[0x2100 / 4], 0);
    }

    #[test]
    fn unbound_controllers_do_not_arm_sources() {
        let mut registers = [0u32; 2];
        let mut state = SourceConfig::default();
        let source = NonZeroU32::new(1).unwrap();
        for capacity in [0, 2] {
            let contexts = CpuEndpointsBuilder::new(capacity).freeze();
            with_port(&mut registers, &contexts, |port| {
                assert_eq!(
                    state.set_affinity(port, source, &contexts, IrqAffinity::Any),
                    Err(IrqError::Controller)
                );
                assert_eq!(
                    state.set_enabled(port, source, true),
                    Err(IrqError::Controller)
                );
                assert!(!state.enabled);
            });
        }
        assert_eq!(registers[1], 0);
    }

    fn with_port(
        words: &mut [u32],
        contexts: &CpuEndpoints<PlicContextId>,
        run: impl FnOnce(&PlicPort<Gate>),
    ) {
        let size = size_of_val(words);
        let base = NonNull::from(words).cast();
        // SAFETY: The complete, aligned slice stays initialized and exclusively
        // borrowed until the local port and any borrowed claims are dropped.
        // These tests perform only single-threaded volatile u32 accesses.
        let plic = unsafe { Plic::new(base, size) };
        let port = plic
            .into_port(1, contexts.iter().map(|(_, id)| *id), || {
                Gate(RawSpinLock::new_initialized(()))
            })
            .unwrap();
        run(&port);
    }
}
