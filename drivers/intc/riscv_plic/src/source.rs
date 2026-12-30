//! Per-source transactions and short, nested enable-word updates.

use core::num::NonZeroU32;

use crate::{CONTEXT_COUNT, PlicContextId, PlicError, PlicPort, claim::Deferred, registers::fence};

const DEFAULT_PRIORITY: u32 = 1;

pub(super) struct Source<L> {
    lock: L,
    deferred: Deferred,
}

impl<L> Source<L> {
    pub(super) fn new(lock: L) -> Self {
        Self {
            lock,
            deferred: Deferred::default(),
        }
    }
}

/// Mutual exclusion usable from both control and hard interrupt context.
///
/// Disable local interrupts before acquiring the lock. The guard must release
/// the lock before restoring the previous interrupt state, including when
/// nested. Acquisition must not sleep, allocate or invoke external handlers.
pub trait IrqSaveLock {
    /// Unlocks and restores the previous local interrupt state on drop.
    type Guard<'a>
    where
        Self: 'a;

    /// Acquires an independent, non-recursive gate.
    fn lock_irqsave(&self) -> Self::Guard<'_>;

    /// Takes the word gate inside a source gate. Implementations with lock
    /// dependency tracking can assign this acquisition a nested subclass.
    fn lock_irqsave_nested(&self) -> Self::Guard<'_> {
        self.lock_irqsave()
    }
}

impl<L: IrqSaveLock> PlicPort<L> {
    /// Returns the highest implemented source ID.
    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    /// Checks a selection without touching hardware, including when the
    /// caller is changing the future destination of a masked source.
    pub fn validate_configuration(
        &self,
        source: NonZeroU32,
        targets: &[PlicContextId],
    ) -> Result<(), PlicError> {
        if source.get() as usize > self.source_count() {
            return Err(PlicError::InvalidSource);
        }
        if targets.is_empty() {
            return Err(PlicError::InvalidContext);
        }
        if targets != self.contexts() {
            for &context in targets {
                self.validate_context(context)?;
            }
        }
        Ok(())
    }

    /// Arms a source on exactly the requested contexts. All targets must
    /// belong to this instance. Remove the old route before adding a new one.
    /// A rejected write restores only the bits changed here. On
    /// [`PlicError::RestoreFailed`] the caller must keep the source reserved
    /// and confirm masking before attempting to reuse it.
    pub fn configure_source(
        &self,
        source: NonZeroU32,
        targets: &[PlicContextId],
    ) -> Result<(), PlicError> {
        self.validate_configuration(source, targets)?;
        self.lock_source(source)?.route(targets)
    }

    /// Masks a source in every owned context, preserving its priority.
    pub fn disable_source(&self, source: NonZeroU32) -> Result<(), PlicError> {
        self.lock_source(source)?.route(&[])
    }

    pub(super) fn lock_source(&self, source: NonZeroU32) -> Result<SourceGate<'_, L>, PlicError> {
        let slot = self
            .sources
            .get(source.get() as usize - 1)
            .ok_or(PlicError::InvalidSource)?;
        let guard = slot.lock.lock_irqsave();
        fence();
        Ok(SourceGate {
            port: self,
            source,
            deferred: &slot.deferred,
            _guard: guard,
        })
    }
}

/// One source transaction. The validated source, owned contexts and mapping
/// are immutable, so no range check can fail partway through a transaction.
pub(super) struct SourceGate<'a, L: IrqSaveLock + 'a> {
    pub(super) port: &'a PlicPort<L>,
    pub(super) source: NonZeroU32,
    pub(super) deferred: &'a Deferred,
    _guard: L::Guard<'a>,
}

impl<L: IrqSaveLock> SourceGate<'_, L> {
    // Only the control path needs rollback storage. Index it by the frozen
    // context ordinal. A completion never builds a routing snapshot.
    fn route(&self, targets: &[PlicContextId]) -> Result<(), PlicError> {
        // Do not snapshot a temporary enable or replace unfinished cleanup.
        self.retry_completion()?;
        let mut changed = ChangedContexts::default();
        let priority = self.priority();
        let result = self.apply(targets, &mut changed);
        if let Err(error) = result {
            self.restore(targets, priority, &changed)
                .map_err(|_| PlicError::RestoreFailed)?;
            return Err(error);
        }
        Ok(())
    }

    fn apply(
        &self,
        targets: &[PlicContextId],
        changed: &mut ChangedContexts,
    ) -> Result<(), PlicError> {
        if targets != self.port.contexts() {
            for &context in self.port.contexts() {
                if !targets.contains(&context) && self.set_enabled(context, false)? {
                    changed.record(context);
                }
            }
        }
        if !targets.is_empty() {
            self.set_priority(DEFAULT_PRIORITY)?;
            for &context in targets {
                if self.set_enabled(context, true)? {
                    changed.record(context);
                }
            }
        }
        Ok(())
    }

    fn restore(
        &self,
        targets: &[PlicContextId],
        priority: u32,
        changed: &ChangedContexts,
    ) -> Result<(), PlicError> {
        // Never reopen the old receiver while a new one may still be live.
        for &context in targets {
            if changed.contains(context) {
                self.set_enabled(context, false)?;
            }
        }
        if self.priority() != priority {
            self.set_priority(priority)?;
        }
        for &context in self.port.contexts() {
            if changed.contains(context) && !targets.contains(&context) {
                self.set_enabled(context, true)?;
            }
        }
        Ok(())
    }

    pub(super) fn priority(&self) -> u32 {
        self.port
            .registers
            .get_priority(self.source)
            .expect("validated priority")
    }

    pub(super) fn set_priority(&self, value: u32) -> Result<(), PlicError> {
        self.port.registers.set_priority(self.source, value)?;
        fence();
        if self.priority() != value {
            return Err(PlicError::WriteRejected);
        }
        Ok(())
    }

    pub(super) fn is_enabled(&self, context: PlicContextId) -> bool {
        self.port
            .registers
            .is_enabled(self.source, context.ordinal())
            .expect("validated enable bit")
    }

    pub(super) fn set_enabled(
        &self,
        context: PlicContextId,
        enabled: bool,
    ) -> Result<bool, PlicError> {
        // Word indices are shared across contexts. The word gate is nested
        // only around this one RMW, never another source or completion.
        let index = (self.source.get() / u32::BITS) as usize;
        let _word = self.port.words[index].lock_irqsave_nested();
        fence();
        let result = self
            .port
            .registers
            .change_enabled(self.source, context.ordinal(), enabled);
        fence();
        result
    }
}

// Only bits changed by this operation may be reversed. In particular, never
// restore a whole enable word over a concurrent update of a neighbour.
struct ChangedContexts([u64; CONTEXT_COUNT.div_ceil(64)]);

impl Default for ChangedContexts {
    fn default() -> Self {
        Self([0; CONTEXT_COUNT.div_ceil(64)])
    }
}

impl ChangedContexts {
    fn record(&mut self, context: PlicContextId) {
        self.0[context.ordinal() / 64] |= 1 << (context.ordinal() % 64);
    }

    fn contains(&self, context: PlicContextId) -> bool {
        self.0[context.ordinal() / 64] & (1 << (context.ordinal() % 64)) != 0
    }
}

impl<L: IrqSaveLock> Drop for SourceGate<'_, L> {
    fn drop(&mut self) {
        // The final MMIO write must precede release of the source lock.
        fence();
    }
}
