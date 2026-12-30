//! Hardware context identity and threshold setup.

use crate::{CONTEXT_COUNT, PlicError};
#[cfg(any(feature = "alloc", test))]
use crate::{IrqSaveLock, PlicPort, registers::fence};

/// Hardware context ordinal, independent of logical CPU numbering.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PlicContextId(u16);

impl PlicContextId {
    /// Checks a zero-based ordinal against the PLIC register layout.
    pub fn new(ordinal: usize) -> Result<Self, PlicError> {
        if ordinal >= CONTEXT_COUNT {
            return Err(PlicError::InvalidContext);
        }
        Ok(Self(ordinal as u16))
    }

    /// Returns the hardware register block index.
    pub const fn ordinal(self) -> usize {
        self.0 as usize
    }
}

#[cfg(any(feature = "alloc", test))]
impl<L: IrqSaveLock> PlicPort<L> {
    /// Returns every hardware context owned by this port.
    pub fn contexts(&self) -> &[PlicContextId] {
        &self.contexts
    }

    /// Opens the threshold for one owned context during hart bring-up.
    /// This never clears an enable word or changes a source priority.
    pub fn init_context(&self, context: PlicContextId) -> Result<(), PlicError> {
        self.validate_context(context)?;
        let _guard = self.threshold.lock_irqsave();
        fence();
        self.registers.init_by_context(context.ordinal())?;
        fence();
        Ok(())
    }

    pub(super) fn validate_context(&self, context: PlicContextId) -> Result<(), PlicError> {
        self.contexts
            .binary_search(&context)
            .map(|_| ())
            .map_err(|_| PlicError::InvalidContext)
    }
}
