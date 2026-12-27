//! RISC-V PLIC control transactions.
//!
//! The RISC-V backend supplies the real register handler and the frozen
//! CPU-to-context table. Source identity and context selection are validated
//! before any write, so every selected register access is guaranteed valid by
//! construction; the transaction code therefore contains no partial-MMIO
//! rollback path. Gate ordering, fail-closed enable, affinity movement and the
//! masked-target completion protocol are implemented once.

use alloc::{boxed::Box, vec::Vec};
use core::num::NonZeroU32;

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};
use irq_framework::{IrqAffinity, IrqError};

use crate::{irq::endpoint::CpuEndpoints, irq_routing::PlicContextId};

/// Priority programmed for a source that must be able to interrupt.
pub(crate) const DEFAULT_PRIORITY: u32 = 1;

/// Number of source enable bits in one PLIC context enable word.
const ENABLE_WORD_BITS: usize = 32;

/// Register operations one PLIC control transaction needs.
///
/// The caller validates the source against [`Self::source_count`] and every
/// context against the frozen endpoint table before calling these methods, so
/// the register boundary is infallible.
pub(crate) trait PlicRegisters: Send + Sync {
    /// Number of addressable sources. Valid source ids are `1..=count`.
    fn source_count(&self) -> usize;

    fn set_priority(&self, source: NonZeroU32, value: u32);

    fn priority(&self, source: NonZeroU32) -> u32;

    fn enable(&self, source: NonZeroU32, context: usize);

    fn disable(&self, source: NonZeroU32, context: usize);

    fn is_enabled(&self, source: NonZeroU32, context: usize) -> bool;

    fn complete(&self, source: NonZeroU32, context: usize);
}

/// IRQ-safe gates shared by control transactions and completion.
///
/// One gate per source serializes that source's priority, routing and
/// completion transactions. One gate per enable word serializes the
/// read-modify-write of each bit map word, so a completion's temporary bit
/// cannot drop an adjacent source's enable bit. Gates are shared by context,
/// which is conservative: different contexts use different words, so sharing
/// only shortens the lock set.
pub(crate) struct PlicGates {
    source: Box<[RawSpinLock<()>]>,
    enable_word: Box<[RawSpinLock<()>]>,
}

impl PlicGates {
    /// Creates the gate set for `sources` addressable source ids.
    pub(crate) fn new(sources: usize) -> Self {
        Self {
            source: gates(sources),
            // Source `s` lives in enable word `s / 32`, so a controller with
            // `sources` as its largest source needs `sources / 32 + 1` words.
            enable_word: gates(sources / ENABLE_WORD_BITS + 1),
        }
    }

    fn source_gate(&self, source: NonZeroU32) -> &RawSpinLock<()> {
        &self.source[source.get() as usize - 1]
    }

    fn enable_word_gate(&self, source: NonZeroU32) -> &RawSpinLock<()> {
        &self.enable_word[source.get() as usize / ENABLE_WORD_BITS]
    }

    /// Reports whether two sources share one hardware enable word.
    #[cfg(test)]
    fn shares_enable_word(&self, left: NonZeroU32, right: NonZeroU32) -> bool {
        core::ptr::eq(self.enable_word_gate(left), self.enable_word_gate(right))
    }

    /// Excludes every other control or completion transaction on `source`.
    ///
    /// Returns [`IrqError::InvalidIrq`] before touching any gate when the
    /// source is outside the controller's declared capacity.
    pub(crate) fn lock_source<'a>(
        &'a self,
        registers: &'a dyn PlicRegisters,
        source: NonZeroU32,
    ) -> Result<SourceGate<'a>, IrqError> {
        if source.get() as usize > registers.source_count() {
            return Err(IrqError::InvalidIrq);
        }
        Ok(SourceGate {
            registers,
            source,
            gates: self,
            _guard: self.source_gate(source).lock_irqsave(),
        })
    }
}

fn gates(count: usize) -> Box<[RawSpinLock<()>]> {
    (0..count)
        .map(|_| RawSpinLock::new(()))
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

/// Exclusive access to one source, in the fixed source-then-word order.
pub(crate) struct SourceGate<'a> {
    registers: &'a dyn PlicRegisters,
    source: NonZeroU32,
    gates: &'a PlicGates,
    _guard: RawSpinLockIrqSaveGuard<'a, ()>,
}

impl SourceGate<'_> {
    pub(crate) fn set_priority(&self, value: u32) {
        self.registers.set_priority(self.source, value);
    }

    fn priority(&self) -> u32 {
        self.registers.priority(self.source)
    }

    /// Writes one context enable bit while holding the gate of its word.
    pub(crate) fn set_enabled(&self, context: usize, enabled: bool) {
        let _word = self.gates.enable_word_gate(self.source).lock_irqsave();
        if enabled {
            self.registers.enable(self.source, context);
        } else {
            self.registers.disable(self.source, context);
        }
    }

    fn is_enabled(&self, context: usize) -> bool {
        self.registers.is_enabled(self.source, context)
    }

    /// Completes one claim in the context that performed it.
    ///
    /// A PLIC ignores a completion write for a source that is disabled in that
    /// context, so a source masked while its gateway was claimed is
    /// temporarily re-enabled. Priority zero is programmed for the whole
    /// window: the temporarily enabled line must not be claimable by another
    /// context before the completion lands. The saved priority and the
    /// original enable bit are then restored, and because both values are read
    /// and written under this source's gate, a concurrent enable or affinity
    /// transaction cannot interleave with them.
    pub(crate) fn complete(&self, context: usize) {
        if self.is_enabled(context) {
            self.registers.complete(self.source, context);
            return;
        }

        let priority = self.priority();
        self.set_priority(0);
        mmio_barrier();
        self.set_enabled(context, true);
        mmio_barrier();
        self.registers.complete(self.source, context);
        self.set_enabled(context, false);
        mmio_barrier();
        self.set_priority(priority);
        mmio_barrier();
    }
}

/// One control-plane transaction set over a PLIC instance.
///
/// Software state (logical enabled and affinity per source) stays with the
/// controller object. The frozen context table proves every target context was
/// validated during topology construction, so this type only validates the
/// source and the requested affinity before programming hardware.
pub(crate) struct PlicControl<'a> {
    registers: &'a dyn PlicRegisters,
    contexts: &'a CpuEndpoints<PlicContextId>,
    gates: &'a PlicGates,
}

impl<'a> PlicControl<'a> {
    pub(crate) const fn new(
        registers: &'a dyn PlicRegisters,
        contexts: &'a CpuEndpoints<PlicContextId>,
        gates: &'a PlicGates,
    ) -> Self {
        Self {
            registers,
            contexts,
            gates,
        }
    }

    /// Enables `source` on the context set selected by `affinity`.
    ///
    /// Fails without committing any hardware change when the source is out of
    /// range, the fixed CPU has no endpoint in this instance, or no context is
    /// bound at all.
    pub(crate) fn enable_source(
        &self,
        source: NonZeroU32,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        let target = self.target_context(affinity)?;
        if target.is_none() && !self.contexts.has_bound() {
            warn!("PLIC source {} has no supervisor context", source.get());
            return Err(IrqError::Controller);
        }

        let gate = self.gates.lock_source(self.registers, source)?;
        // Priority is raised before the enable bits so no target context can
        // deliver the source with the reserved "never interrupt" value.
        gate.set_priority(DEFAULT_PRIORITY);
        self.write_targets(&gate, target, true);
        Ok(())
    }

    pub(crate) fn disable_source(&self, source: NonZeroU32) -> Result<(), IrqError> {
        let gate = self.gates.lock_source(self.registers, source)?;
        for (_, context) in self.contexts.iter() {
            let context = context.ordinal();
            if gate.is_enabled(context) {
                gate.set_enabled(context, false);
            }
        }
        Ok(())
    }

    /// Moves an enabled source to `affinity` without arming both routings.
    ///
    /// A source that is logically disabled is only re-targeted in software:
    /// the next enable must not happen before the caller asks for it.
    pub(crate) fn set_source_affinity(
        &self,
        source: NonZeroU32,
        affinity: IrqAffinity,
        was_enabled: bool,
    ) -> Result<(), IrqError> {
        let target = self.target_context(affinity)?;
        if !was_enabled {
            return Ok(());
        }
        if !self.contexts.has_bound() {
            return Err(IrqError::Controller);
        }

        let gate = self.gates.lock_source(self.registers, source)?;
        self.write_targets(&gate, None, false);
        self.write_targets(&gate, target, true);
        Ok(())
    }

    fn target_context(&self, affinity: IrqAffinity) -> Result<Option<usize>, IrqError> {
        match affinity {
            IrqAffinity::Any => Ok(None),
            IrqAffinity::Fixed(cpu) => self
                .contexts
                .get(cpu.0)
                .map(|context| Some(context.ordinal()))
                .ok_or(IrqError::InvalidCpu),
        }
    }

    fn write_targets(&self, gate: &SourceGate<'_>, target: Option<usize>, enabled: bool) {
        if let Some(context) = target {
            gate.set_enabled(context, enabled);
        } else {
            for (_, context) in self.contexts.iter() {
                gate.set_enabled(context.ordinal(), enabled);
            }
        }
    }
}

/// Orders the MMIO writes of one transaction before the access that depends
/// on them.
///
/// `write_volatile` says nothing about the order of two device accesses in the
/// Rust memory model, so each dependency gets an explicit fence. Control-plane
/// PLIC code only exists on RISC-V.
fn mmio_barrier() {
    #[cfg(target_arch = "riscv64")]
    ax_cpu::barrier::data_fence();
}

#[cfg(test)]
mod tests {
    use irq_framework::CpuId;

    use super::*;
    use crate::irq::endpoint::CpuEndpointsBuilder;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Event {
        Priority(u32),
        Enable { context: usize, priority: u32 },
        Disable { context: usize },
        Complete { context: usize, accepted: bool },
    }

    /// Register model that records the order and the claim conditions of every
    /// access, and refuses a completion the way hardware does: a source that
    /// is disabled in the target context is not completed.
    #[derive(Default)]
    struct MockState {
        priorities: Vec<u32>,
        enabled: Vec<Vec<bool>>,
        events: Vec<Event>,
    }

    struct MockRegisters {
        sources: usize,
        state: RawSpinLock<MockState>,
    }

    impl MockRegisters {
        fn new(sources: usize, contexts: usize) -> Self {
            Self {
                sources,
                state: RawSpinLock::new(MockState {
                    priorities: vec![0; sources + 1],
                    enabled: vec![vec![false; sources + 1]; contexts],
                    events: Vec::new(),
                }),
            }
        }

        fn events(&self) -> Vec<Event> {
            self.state.lock_irqsave().events.clone()
        }

        fn clear_events(&self) {
            self.state.lock_irqsave().events.clear();
        }

        fn priority(&self, source: u32) -> u32 {
            self.state.lock_irqsave().priorities[source as usize]
        }

        fn is_armed(&self, source: u32, context: usize) -> bool {
            self.state.lock_irqsave().enabled[context][source as usize]
        }
    }

    impl PlicRegisters for MockRegisters {
        fn source_count(&self) -> usize {
            self.sources
        }

        fn set_priority(&self, source: NonZeroU32, value: u32) {
            let mut state = self.state.lock_irqsave();
            state.priorities[source.get() as usize] = value;
            state.events.push(Event::Priority(value));
        }

        fn priority(&self, source: NonZeroU32) -> u32 {
            self.state.lock_irqsave().priorities[source.get() as usize]
        }

        fn enable(&self, source: NonZeroU32, context: usize) {
            let mut state = self.state.lock_irqsave();
            let priority = state.priorities[source.get() as usize];
            state.enabled[context][source.get() as usize] = true;
            state.events.push(Event::Enable { context, priority });
        }

        fn disable(&self, source: NonZeroU32, context: usize) {
            let mut state = self.state.lock_irqsave();
            state.enabled[context][source.get() as usize] = false;
            state.events.push(Event::Disable { context });
        }

        fn is_enabled(&self, source: NonZeroU32, context: usize) -> bool {
            self.state.lock_irqsave().enabled[context][source.get() as usize]
        }

        fn complete(&self, source: NonZeroU32, context: usize) {
            let mut state = self.state.lock_irqsave();
            let accepted = state.enabled[context][source.get() as usize];
            state.events.push(Event::Complete { context, accepted });
        }
    }

    fn contexts(slots: &[Option<usize>]) -> CpuEndpoints<PlicContextId> {
        let mut builder = CpuEndpointsBuilder::new(slots.len());
        for (cpu_idx, slot) in slots.iter().enumerate() {
            if let Some(context) = slot {
                builder
                    .bind(cpu_idx, PlicContextId::new(*context).unwrap())
                    .unwrap();
            }
        }
        builder.freeze()
    }

    fn source(id: u32) -> NonZeroU32 {
        NonZeroU32::new(id).unwrap()
    }

    #[test]
    fn unbound_context_tables_fail_before_programming_priority() {
        // Both a zero-slot table and a CPU-sized table with every slot empty
        // must reject the same enable transaction without any hardware write.
        for contexts in [contexts(&[]), contexts(&[None, None])] {
            let registers = MockRegisters::new(4, 2);
            let gates = PlicGates::new(4);
            let control = PlicControl::new(&registers, &contexts, &gates);

            assert_eq!(
                control.enable_source(source(1), IrqAffinity::Any),
                Err(IrqError::Controller)
            );
            assert!(registers.events().is_empty());
            assert_eq!(registers.priority(1), 0);
        }
    }

    #[test]
    fn invalid_sources_and_unbound_cpus_are_rejected_before_any_write() {
        let registers = MockRegisters::new(4, 1);
        let contexts = contexts(&[Some(0)]);
        let gates = PlicGates::new(4);
        let control = PlicControl::new(&registers, &contexts, &gates);

        assert_eq!(
            control.enable_source(source(5), IrqAffinity::Any),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(
            control.enable_source(source(1), IrqAffinity::Fixed(CpuId(1))),
            Err(IrqError::InvalidCpu)
        );
        assert_eq!(
            control.set_source_affinity(source(1), IrqAffinity::Fixed(CpuId(1)), true),
            Err(IrqError::InvalidCpu)
        );
        assert_eq!(
            gates.lock_source(&registers, source(5)).err(),
            Some(IrqError::InvalidIrq)
        );
        assert!(registers.events().is_empty());
    }

    #[test]
    fn equal_source_and_context_numbers_are_local_to_the_plic_instance() {
        let a = MockRegisters::new(10, 2);
        let b = MockRegisters::new(10, 2);
        let a_gates = PlicGates::new(10);
        let b_gates = PlicGates::new(10);
        let a_cpus = contexts(&[Some(1), None]);
        let b_cpus = contexts(&[None, Some(1)]);
        let left = PlicControl::new(&a, &a_cpus, &a_gates);
        let right = PlicControl::new(&b, &b_cpus, &b_gates);
        left.enable_source(source(10), IrqAffinity::Any).unwrap();
        assert!(b.events().is_empty());
        right.enable_source(source(10), IrqAffinity::Any).unwrap();
        b.clear_events();
        left.disable_source(source(10)).unwrap();
        a_gates.lock_source(&a, source(10)).unwrap().complete(1);
        assert!(!a.is_armed(10, 1));
        assert!(b.is_armed(10, 1));
        assert!(b.events().is_empty());
        b_gates.lock_source(&b, source(10)).unwrap().complete(1);
        assert_eq!(
            b.events(),
            [Event::Complete {
                context: 1,
                accepted: true
            }]
        );
    }

    #[test]
    fn fixed_affinity_arms_only_the_selected_context() {
        let registers = MockRegisters::new(40, 2);
        // Source 31 shares the enable word of source 1; it must survive the
        // transaction even though both are written through one word gate.
        registers.enable(source(31), 0);
        registers.clear_events();

        let contexts = contexts(&[Some(0), Some(1)]);
        let gates = PlicGates::new(40);
        let control = PlicControl::new(&registers, &contexts, &gates);

        control
            .enable_source(source(1), IrqAffinity::Fixed(CpuId(1)))
            .unwrap();

        assert_eq!(
            registers.events(),
            vec![
                Event::Priority(DEFAULT_PRIORITY),
                Event::Enable {
                    context: 1,
                    priority: DEFAULT_PRIORITY,
                },
            ]
        );
        assert!(!registers.is_armed(1, 0));
        assert!(registers.is_armed(1, 1));
        assert!(registers.is_armed(31, 0));
    }

    #[test]
    fn disabled_affinity_change_does_not_arm_hardware() {
        let registers = MockRegisters::new(4, 2);
        let contexts = contexts(&[Some(0), Some(1)]);
        let gates = PlicGates::new(4);
        let control = PlicControl::new(&registers, &contexts, &gates);

        control
            .set_source_affinity(source(1), IrqAffinity::Fixed(CpuId(1)), false)
            .unwrap();

        assert!(registers.events().is_empty());
        assert!(!registers.is_armed(1, 0));
        assert!(!registers.is_armed(1, 1));
    }

    #[test]
    fn affinity_change_clears_the_old_context_before_arming_the_new_one() {
        let registers = MockRegisters::new(4, 2);
        let contexts = contexts(&[Some(0), Some(1)]);
        let gates = PlicGates::new(4);
        let control = PlicControl::new(&registers, &contexts, &gates);

        control
            .enable_source(source(1), IrqAffinity::Fixed(CpuId(0)))
            .unwrap();
        registers.clear_events();

        control
            .set_source_affinity(source(1), IrqAffinity::Fixed(CpuId(1)), true)
            .unwrap();

        // Every bound context is cleared before the new target is armed, so
        // the source is never armed on the old and the new routing at once.
        assert_eq!(
            registers.events(),
            vec![
                Event::Disable { context: 0 },
                Event::Disable { context: 1 },
                Event::Enable {
                    context: 1,
                    priority: DEFAULT_PRIORITY,
                },
            ]
        );
        assert!(!registers.is_armed(1, 0));
        assert!(registers.is_armed(1, 1));
    }

    #[test]
    fn masked_target_completion_re_enables_under_priority_zero_and_restores_state() {
        let registers = MockRegisters::new(40, 2);
        let contexts = contexts(&[Some(0), Some(1)]);
        let gates = PlicGates::new(40);
        let control = PlicControl::new(&registers, &contexts, &gates);

        control
            .enable_source(source(1), IrqAffinity::Fixed(CpuId(0)))
            .unwrap();
        // A neighbour source in the same enable word must keep its bit.
        registers.enable(source(31), 0);
        control.disable_source(source(1)).unwrap();
        registers.clear_events();

        gates
            .lock_source(&registers, source(1))
            .unwrap()
            .complete(0);

        assert_eq!(
            registers.events(),
            vec![
                Event::Priority(0),
                Event::Enable {
                    context: 0,
                    priority: 0,
                },
                Event::Complete {
                    context: 0,
                    accepted: true,
                },
                Event::Disable { context: 0 },
                Event::Priority(DEFAULT_PRIORITY),
            ]
        );
        assert!(!registers.is_armed(1, 0));
        assert!(registers.is_armed(31, 0));
        assert_eq!(registers.priority(1), DEFAULT_PRIORITY);
    }

    #[test]
    fn enabled_target_completion_writes_once_without_touching_routing() {
        let registers = MockRegisters::new(4, 2);
        let contexts = contexts(&[Some(0), Some(1)]);
        let gates = PlicGates::new(4);
        let control = PlicControl::new(&registers, &contexts, &gates);

        control
            .enable_source(source(1), IrqAffinity::Fixed(CpuId(1)))
            .unwrap();
        registers.clear_events();

        gates
            .lock_source(&registers, source(1))
            .unwrap()
            .complete(1);

        assert_eq!(
            registers.events(),
            vec![Event::Complete {
                context: 1,
                accepted: true,
            }]
        );
        assert!(registers.is_armed(1, 1));
        assert_eq!(registers.priority(1), DEFAULT_PRIORITY);
    }

    #[test]
    fn enable_word_gates_follow_the_plic_source_word_layout() {
        let gates = PlicGates::new(40);

        // Word 0 holds sources 1..=31, word 1 holds 32..=63. The gate index
        // must match the hardware word the driver read-modify-writes, or two
        // concurrent enables of sources 32 and 33 can lose each other's bit.
        assert!(gates.shares_enable_word(source(1), source(31)));
        assert!(!gates.shares_enable_word(source(1), source(32)));
        assert!(gates.shares_enable_word(source(32), source(33)));
        assert!(gates.shares_enable_word(source(33), source(40)));
    }
}
