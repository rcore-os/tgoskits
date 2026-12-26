//! Hardware setup at the two runtime boot stages.

/// Per-CPU hardware initialization with local interrupts masked.
///
/// The runtime owns the trap table, scheduler clock, IRQ registration and
/// online transition. A hook must return with local interrupts still masked.
#[trait_ffi::def_extern_trait(mod_path = "init", gen_caller)]
pub trait InitIf {
    /// Prepares the primary CPU's early console and monotonic counter.
    ///
    /// The CPU-local area and trap vectors are installed. The allocator and
    /// final page tables need not exist yet. The runtime samples the counter
    /// on return. `arg` is the opaque boot argument chosen by the platform.
    fn init_early(cpu_id: usize, arg: usize);

    /// Makes the secondary CPU's counter readable under the same conditions.
    #[cfg(feature = "smp")]
    fn init_early_secondary(cpu_id: usize);

    /// Finishes device setup once memory and the primary scheduler are ready.
    ///
    /// Use this hook for shared resources needed before IRQ registration and
    /// driver probing. The CPU has not yet been published online.
    fn init_later(_cpu_id: usize, _arg: usize) {}

    /// Finishes CPU-local device setup after the secondary scheduler is ready.
    #[cfg(feature = "smp")]
    fn init_later_secondary(_cpu_id: usize) {}
}
