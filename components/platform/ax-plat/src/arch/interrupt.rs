//! Interrupt control for the processor executing the caller.

/// Processor operations that control delivery of maskable local interrupts.
#[trait_ffi::def_extern_trait(mod_path = "arch::interrupt", gen_caller)]
pub trait LocalInterrupts {
    /// Enables delivery of local interrupts.
    fn enable_irqs();

    /// Masks delivery of local interrupts.
    fn disable_irqs();

    /// Reports whether local interrupts are enabled.
    fn irqs_enabled() -> bool;

    /// Waits for an interrupt with delivery already enabled.
    fn wait_for_irqs();

    /// Waits with local interrupts initially masked, enabling them before return.
    fn wait_for_irqs_disabled();

    /// Masks interrupts and halts local execution until the processor wakes up.
    fn halt();
}
