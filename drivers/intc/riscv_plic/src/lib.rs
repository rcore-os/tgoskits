//! RISC-V Platform-Level Interrupt Controller
//! <https://github.com/riscv/riscv-plic-spec/blob/master/riscv-plic.adoc>

#![no_std]

#[cfg(any(feature = "alloc", test))]
extern crate alloc;
#[cfg(test)]
extern crate std;

#[cfg(any(feature = "alloc", test))]
mod claim;
mod context;
mod registers;
#[cfg(any(feature = "alloc", test))]
mod source;

#[cfg(any(feature = "alloc", test))]
use alloc::boxed::Box;

#[cfg(any(feature = "alloc", test))]
pub use claim::PlicClaim;
pub use context::PlicContextId;
use registers::Registers;
pub use registers::{
    CONTEXT_COUNT, PLICRegs, PlicError, REGISTERS_SIZE, SOURCE_COUNT, required_mapping_size,
};
#[cfg(any(feature = "alloc", test))]
pub use source::IrqSaveLock;

/// Exclusive, allocation-free register access for one PLIC.
///
/// All state-changing operations, including destructive claim reads, require
/// exclusive access. With the `alloc` feature, `into_port` consumes this
/// handle before concurrent use.
pub struct Plic {
    registers: Registers,
}

#[cfg(any(feature = "alloc", test))]
/// The only shared register owner for a PLIC. All storage is fixed at probe.
pub struct PlicPort<L> {
    registers: Registers,
    contexts: Box<[PlicContextId]>,
    sources: Box<[source::Source<L>]>,
    words: Box<[L]>,
    threshold: L,
}

#[cfg(any(feature = "alloc", test))]
impl Plic {
    /// Consumes exclusive access, resets owned contexts and prepares the
    /// shared port. Each call to `new_lock` must create an independent lock.
    ///
    /// The source range and entire mapping are checked before any write.
    /// Pass only contexts owned by this execution environment.
    pub fn into_port<L: IrqSaveLock>(
        mut self,
        source_count: usize,
        contexts: impl IntoIterator<Item = PlicContextId>,
        mut new_lock: impl FnMut() -> L,
    ) -> Result<PlicPort<L>, PlicError> {
        let mut contexts: Box<[_]> = contexts.into_iter().collect();
        contexts.sort_unstable();
        self.check_mapping(
            source_count,
            contexts.last().copied().map(PlicContextId::ordinal),
        )?;
        if contexts.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(PlicError::InvalidContext);
        }

        let sources = (0..source_count)
            .map(|_| source::Source::new(new_lock()))
            .collect();
        let words = (0..=source_count / u32::BITS as usize)
            .map(|_| new_lock())
            .collect();
        let threshold = new_lock();
        self.disable_all_sources(source_count)?;
        for context in &contexts {
            self.reset_context(context.ordinal())?;
        }
        registers::fence();
        Ok(PlicPort {
            registers: self.registers,
            contexts,
            sources,
            words,
            threshold,
        })
    }
}

#[cfg(test)]
mod tests;
