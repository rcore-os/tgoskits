//! Execution-context scopes separate from lock backend selection.

use core::marker::PhantomData;

use trait_ffi::def_extern_trait;

pub use crate::context_state::ContextState;

/// Keep the caller's context unchanged.
#[doc(hidden)]
pub const CONTEXT_RAW: u8 = 0;
/// Prevent preemption.
pub const CONTEXT_PREEMPT: u8 = 1;
/// Save and disable local IRQs.
pub const CONTEXT_IRQSAVE: u8 = 2;
/// Prevent preemption, then save and disable local IRQs.
pub const CONTEXT_PREEMPT_IRQSAVE: u8 = 3;

/// Execution-context entry and restoration.
///
/// # Safety
/// Restore the exact saved state on the originating CPU. Combined scopes
/// restore IRQs before releasing preemption. An unsuccessful or unwinding
/// entry must roll back its changes. Providers must not mistakenly enable
/// interrupts when the entry context already had them disabled.
#[def_extern_trait(mod_path = "context")]
pub unsafe trait ContextOps {
    /// Enters the selected context and returns its restore token.
    fn enter(context: u8) -> ContextState;

    /// Releases the matching entry.
    ///
    /// # Safety
    /// The token must come from the corresponding entry on this CPU. Release
    /// each token only once, in the order required by the context provider.
    unsafe fn exit(context: u8, state: ContextState);
}

/// The kernel's specialized IRQ-return preemption boundary.
///
/// # Safety
/// Pair tokens on the current CPU while the outer local IRQ scope is alive.
/// The last release must run the runtime's IRQ-return preemption epilogue.
#[def_extern_trait(mod_path = "context")]
pub unsafe trait IrqReturnOps {
    /// Begins a preemption scope inside a hard-IRQ return boundary.
    fn irq_return_preempt_enter() -> usize;

    /// Completes the IRQ-return preemption boundary.
    ///
    /// # Safety
    /// This requires the matching unconsumed token while local IRQs are disabled.
    unsafe fn irq_return_preempt_exit(state: usize);
}

/// The kernel's hard-interrupt accounting hooks.
///
/// # Safety
/// Report nested hard interrupt entry and exit for the current CPU and never
/// treat these notifications as substitutes for an actual IRQ-save scope.
#[def_extern_trait(mod_path = "context")]
pub unsafe trait HardIrqOps {
    /// Publishes hard-interrupt entry.
    fn hardirq_enter();
    /// Publishes hard-interrupt exit.
    fn hardirq_exit();
}

/// Saves the local interrupt state and disables interrupts on this CPU.
#[doc(hidden)]
#[inline]
pub fn irq_save_and_disable() -> usize {
    context_ops::enter(CONTEXT_IRQSAVE).irq()
}

/// Restores the local IRQ state returned by `irq_save_and_disable`.
///
/// # Safety
/// `state` must be from the matching save on this CPU and restored once in
/// properly nested order. The disabled scope must not have migrated.
#[doc(hidden)]
#[inline]
pub unsafe fn irq_restore(state: usize) {
    // SAFETY: the caller pairs the raw token with its originating scope.
    unsafe { context_ops::exit(CONTEXT_IRQSAVE, ContextState::new(0, state)) };
}

/// Disables preemption until dropped; the scope may not move across threads or CPUs.
pub struct PreemptGuard {
    _guard: ContextGuard<CONTEXT_PREEMPT>,
}

impl PreemptGuard {
    /// Prevents preemption in the current context. Do not sleep while held.
    pub fn new() -> Self {
        Self {
            _guard: ContextGuard::new(),
        }
    }
}

/// Saves and disables local interrupts until dropped.
///
/// Nested scopes must be released inside-out. The guard is local to this CPU,
/// and sleeping or yielding in the guarded scope is not supported.
pub struct IrqSaveGuard {
    _guard: ContextGuard<CONTEXT_IRQSAVE>,
}

impl IrqSaveGuard {
    /// Saves and disables local IRQs in the current context.
    pub fn new() -> Self {
        Self {
            _guard: ContextGuard::new(),
        }
    }

    /// Opens a preemption scope for work completed by a hard-IRQ return epilogue.
    pub fn disable_preempt_for_irq_return(&mut self) -> IrqReturnPreemptGuard<'_> {
        IrqReturnPreemptGuard {
            state: irq_return_ops::irq_return_preempt_enter(),
            _irq_guard: PhantomData,
        }
    }
}

/// Prevents preemption and disables local interrupts until dropped.
///
/// Nested scopes are released inside-out. Drop restores local interrupts first,
/// then the previous preemption state. Do not sleep, yield, or migrate.
pub struct PreemptIrqSaveGuard {
    _guard: ContextGuard<CONTEXT_PREEMPT_IRQSAVE>,
}

impl PreemptIrqSaveGuard {
    /// Enters a preemption-disabled, IRQ-disabled section on this CPU.
    pub fn new() -> Self {
        Self {
            _guard: ContextGuard::new(),
        }
    }
}

impl Default for PreemptGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for IrqSaveGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for PreemptIrqSaveGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// A preemption scope tied to an active IRQ-save guard.
#[must_use = "dropping the guard completes IRQ-return preemption exit"]
pub struct IrqReturnPreemptGuard<'irq> {
    state: usize,
    _irq_guard: PhantomData<&'irq mut IrqSaveGuard>,
}

impl Drop for IrqReturnPreemptGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: the originating IRQ guard is still exclusively borrowed.
        unsafe { irq_return_ops::irq_return_preempt_exit(self.state) };
    }
}

/// Publishes entry into the kernel hard-interrupt lifecycle.
pub fn hardirq_enter() {
    hard_irq_ops::hardirq_enter();
}

/// Publishes exit from the kernel hard-interrupt lifecycle.
pub fn hardirq_exit() {
    hard_irq_ops::hardirq_exit();
}

struct ContextGuard<const CONTEXT: u8> {
    state: ContextState,
    _not_send: PhantomData<*mut ()>,
}

impl<const CONTEXT: u8> ContextGuard<CONTEXT> {
    fn new() -> Self {
        Self {
            state: context_ops::enter(CONTEXT),
            _not_send: PhantomData,
        }
    }
}

impl<const CONTEXT: u8> Drop for ContextGuard<CONTEXT> {
    fn drop(&mut self) {
        // SAFETY: this guard holds the one matching token on the entry CPU.
        unsafe { context_ops::exit(CONTEXT, self.state) };
    }
}
