/// Opaque execution-context restore state returned by the provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct ContextState {
    preempt: usize,
    irq: usize,
}

impl ContextState {
    /// Creates a provider context result.
    #[doc(hidden)]
    pub const fn new(preempt: usize, irq: usize) -> Self {
        Self { preempt, irq }
    }

    /// Returns the provider's preemption restore token.
    #[doc(hidden)]
    pub const fn preempt(self) -> usize {
        self.preempt
    }

    /// Returns the provider's raw local-IRQ restore state.
    #[doc(hidden)]
    pub const fn irq(self) -> usize {
        self.irq
    }
}
