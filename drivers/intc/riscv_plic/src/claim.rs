//! Destructive claim reads and exactly one completion at the original port.

use core::{
    num::NonZeroU32,
    sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::Relaxed},
};

use crate::{
    IrqSaveLock, PlicContextId, PlicError, PlicPort, SOURCE_COUNT, registers::fence,
    source::SourceGate,
};

impl<L: IrqSaveLock> PlicPort<L> {
    /// Claims one pending source. The token borrows this exact port until
    /// completion and holds no locks while the interrupt is being handled.
    pub fn claim(&self, context: PlicContextId) -> Result<Option<PlicClaim<'_, L>>, PlicError> {
        self.validate_context(context)?;
        let Some(source) = self.registers.claim(context.ordinal())? else {
            return Ok(None);
        };
        fence();
        if source.get() as usize > self.source_count() {
            // A real but undeclared source has no gate or software route.
            // Retire it at the claiming context without indexing either.
            if (source.get() as usize) < SOURCE_COUNT {
                self.registers.complete(context.ordinal(), source)?;
                fence();
            }
            return Err(PlicError::UnexpectedSource(source.get()));
        }
        Ok(Some(PlicClaim {
            port: self,
            source,
            progress: Some(Completion {
                context,
                completed: false,
                saved_priority: None,
            }),
        }))
    }

    /// Retries a dropped claim's unfinished work at its original context.
    /// Routing and masking also run this check under the same source lock.
    /// A persistent failure leaves the source reserved and returns
    /// [`PlicError::RestoreFailed`]. Live claim owners retain their own work.
    pub fn retry_completion(&self, source: NonZeroU32) -> Result<(), PlicError> {
        self.lock_source(source)?.retry_completion()
    }
}

/// A single completion obligation on the port and context that claimed it.
/// Drop retries a rejected register write once, then transfers any remaining
/// work to the source for [recovery](PlicPort::retry_completion).
#[must_use]
pub struct PlicClaim<'a, L: IrqSaveLock> {
    port: &'a PlicPort<L>,
    source: NonZeroU32,
    progress: Option<Completion>,
}

struct Completion {
    context: PlicContextId,
    completed: bool,
    saved_priority: Option<u32>,
}

impl<L: IrqSaveLock> PlicClaim<'_, L> {
    /// Hardware source ID read from the claim register.
    pub fn source(&self) -> NonZeroU32 {
        self.source
    }

    /// Completes once and restores any temporary enable. On failure the
    /// returned owner resumes the unfinished step. If EOI was already sent,
    /// subsequent calls only retire the temporary routing state.
    pub fn try_complete(mut self) -> Result<(), Self> {
        let gate = self
            .port
            .lock_source(self.source)
            .expect("validated claim source");
        let mut progress = self.progress.take().expect("outstanding claim");
        progress.check_reconfiguration(&gate);
        if progress.finish(&gate) {
            Ok(())
        } else {
            self.progress = Some(progress);
            Err(self)
        }
    }

    /// Completes as on drop, reporting whether the port had to retain work.
    /// On [`PlicError::RestoreFailed`] the caller no longer owns the token.
    /// Retry via [`PlicPort::retry_completion`], never a second claim read.
    pub fn complete_or_defer(mut self) -> Result<(), PlicError> {
        let progress = self.progress.take().expect("outstanding claim");
        self.retire(progress)
    }

    fn retire(&self, mut progress: Completion) -> Result<(), PlicError> {
        const MAX_ATTEMPTS: usize = 2;
        let gate = self
            .port
            .lock_source(self.source)
            .expect("validated claim source");
        progress.check_reconfiguration(&gate);
        // Bound hard-IRQ work. Publish the exact unfinished step before a
        // competing route change can acquire the source.
        for _ in 0..MAX_ATTEMPTS {
            if progress.finish(&gate) {
                return Ok(());
            }
        }
        gate.deferred.save(&progress);
        Err(PlicError::RestoreFailed)
    }
}

impl<L: IrqSaveLock> Drop for PlicClaim<'_, L> {
    fn drop(&mut self) {
        if let Some(progress) = self.progress.take() {
            // On error the port already owns the remaining work.
            let _ = self.retire(progress);
        }
    }
}

impl Completion {
    // A live caller can release the gate between explicit completion
    // attempts. A newer configuration then owns the enable bits. A deferred
    // retry always runs before reconfiguration and must finish its cleanup.
    fn check_reconfiguration(&mut self, gate: &SourceGate<'_, impl IrqSaveLock>) {
        if self.saved_priority.is_some() && gate.priority() != 0 {
            self.saved_priority = None;
        }
    }

    // The hardware write is irreversible. Keep its progress separate from
    // the reversible priority and enable-bit cleanup.
    fn finish(&mut self, gate: &SourceGate<'_, impl IrqSaveLock>) -> bool {
        if !self.completed {
            if !gate.is_enabled(self.context) {
                let original = gate.priority();
                if gate.set_priority(0).is_err() {
                    return false;
                }
                let saved = *self.saved_priority.get_or_insert(original);
                if gate.set_enabled(self.context, true).is_err() {
                    if gate.set_priority(saved).is_ok() {
                        self.saved_priority = None;
                    }
                    return false;
                }
            }
            fence();
            gate.port
                .registers
                .complete(self.context.ordinal(), gate.source)
                .expect("validated claim");
            fence();
            self.completed = true;
        }
        if let Some(priority) = self.saved_priority {
            if gate.set_enabled(self.context, false).is_err()
                || gate.set_priority(priority).is_err()
            {
                return false;
            }
            self.saved_priority = None;
        }
        true
    }
}

// One gateway can have only one outstanding request. Before EOI the
// gateway is blocked, and after EOI failed cleanup leaves priority zero.
// The source lock orders every access. Relaxed atomics give us safe
// interior mutability without requiring an unsafe lock implementation.
#[derive(Default)]
pub(super) struct Deferred {
    // Zero means empty. Context zero is valid, so store ordinal + 1.
    context: AtomicU16,
    completed: AtomicBool,
    restoring: AtomicBool,
    priority: AtomicU32,
}

impl Deferred {
    fn save(&self, progress: &Completion) {
        self.context
            .store(progress.context.ordinal() as u16 + 1, Relaxed);
        self.completed.store(progress.completed, Relaxed);
        self.restoring
            .store(progress.saved_priority.is_some(), Relaxed);
        if let Some(priority) = progress.saved_priority {
            self.priority.store(priority, Relaxed);
        }
    }
}

impl<L: IrqSaveLock> SourceGate<'_, L> {
    pub(super) fn retry_completion(&self) -> Result<(), PlicError> {
        let slot = self.deferred;
        let Some(ordinal) = slot.context.load(Relaxed).checked_sub(1) else {
            return Ok(());
        };
        let mut progress = Completion {
            context: PlicContextId::new(usize::from(ordinal))?,
            completed: slot.completed.load(Relaxed),
            saved_priority: slot
                .restoring
                .load(Relaxed)
                .then(|| slot.priority.load(Relaxed)),
        };
        if progress.finish(self) {
            slot.context.store(0, Relaxed);
            Ok(())
        } else {
            // The retry itself may have crossed the irreversible EOI.
            slot.save(&progress);
            Err(PlicError::RestoreFailed)
        }
    }
}
