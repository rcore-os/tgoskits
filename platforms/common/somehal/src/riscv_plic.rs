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

/// Hardware selection accepted by the device. Logical policy stays with the
/// IRQ registry. A masked line keeps its target for the next explicit enable.
#[derive(Clone, Copy, Default)]
pub(crate) struct SourceConfig {
    target: Option<PlicContextId>,
    enabled: bool,
}

impl SourceConfig {
    pub(crate) fn snapshot(
        &self,
        contexts: &CpuEndpoints<PlicContextId>,
    ) -> Result<crate::irq::IrqLineState, IrqError> {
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
        if enabled {
            port.configure_source(source, self.targets(port))
                .map_err(controller_error)?;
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
