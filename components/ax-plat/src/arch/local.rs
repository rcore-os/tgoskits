//! Processor register ownership used by the CPU-local runtime.

use core::{num::NonZeroUsize, ptr::NonNull};

use super::KernelTlsBase;

/// Where an architecture publishes the current execution context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurrentContextSource {
    /// A register identifies the execution context independently of the CPU area.
    ArchitectureRegister,
    /// The CPU area must be sampled and rechecked around the current-slot load.
    RuntimeAnchor,
    /// A single register-relative read selects both the CPU and its current slot.
    CpuSelectedAnchor,
}

/// A register observation that could not be validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuLocalRegisterError {
    /// The active execution mode does not support the installed kernel backend.
    UnsupportedHostLevel {
        /// Execution level observed by the backend.
        level: usize,
    },
    /// The current register does not identify a bound execution context.
    CurrentContextMismatch,
}

/// Processor-local registers used by the kernel's execution-context runtime.
///
/// # Safety
///
/// Implementations must preserve the ownership model returned by
/// `current_context_source` and must keep the CPU area selected across a
/// migration-excluded observation. The context switch must publish the
/// architecture register before the incoming context runs.
#[trait_ffi::def_extern_trait(mod_path = "arch::local")]
pub unsafe trait CpuLocalRegisters {
    /// Returns the current-context publication mechanism.
    fn current_context_source() -> CurrentContextSource;

    /// Installs the shutdown-lifetime CPU area and bootstrap context.
    ///
    /// # Safety
    ///
    /// The caller must own an offline CPU with traps masked. Both addresses
    /// must identify validated runtime state that remains live while installed.
    unsafe fn install_cpu_base(
        area_base: NonZeroUsize,
        boot_context: NonNull<()>,
    ) -> Result<(), CpuLocalRegisterError>;

    /// Returns the installed CPU base, or zero before installation.
    ///
    /// # Safety
    ///
    /// The caller must be executing in the kernel environment selected by
    /// this backend, with the processor-local registers initialized.
    unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError>;

    /// Reads the register-selected execution context.
    ///
    /// # Safety
    ///
    /// The caller must keep the resulting execution context alive until the
    /// read is consumed. Runtime-anchor backends read the slot in shared code.
    unsafe fn read_current_context() -> usize;

    /// Publishes a bootstrap context on a register-backed architecture.
    ///
    /// # Safety
    ///
    /// The caller must own the offline or final IRQ-masked switch boundary,
    /// and the context must remain pinned and live while selected. This method
    /// requires the architecture-register publication model.
    unsafe fn write_current_context(context: NonNull<()>);

    /// Returns a register-relative CPU index when the architecture provides it.
    ///
    /// # Safety
    ///
    /// The CPU area must have been installed and the caller must prevent migration.
    unsafe fn read_cpu_index() -> Option<u32>;
}

/// Task-owned TLS registers, linked by images that enable kernel TLS.
///
/// # Safety
///
/// The provider must use the TLS base preserved by the architecture's task
/// switch and must never change a CPU-owned current-context anchor.
#[trait_ffi::def_extern_trait(mod_path = "arch::local")]
pub unsafe trait KernelTlsRegisters {
    /// Reads the active execution context's kernel TLS base.
    fn read_kernel_tls() -> KernelTlsBase;

    /// Writes the active execution context's kernel TLS base.
    ///
    /// # Safety
    ///
    /// The caller must own the bootstrap CPU or IRQ-masked final switch, and
    /// the base must point to valid TLS storage for the selected context.
    unsafe fn write_kernel_tls(base: KernelTlsBase);
}

/// Register-relative preemption operations for CPU-owned preemption state.
///
/// # Safety
///
/// An implementation must target the preemption word of the selected CPU.
/// The increment must exclude migration before a separate read of the owner.
/// Updates must be indivisible with respect to local interrupts.
#[trait_ffi::def_extern_trait(mod_path = "arch::local")]
pub unsafe trait CpuOwnedPreemption {
    /// Increments the selected preemption word before migration can occur.
    ///
    /// # Safety
    ///
    /// The local CPU area must be installed with a live preemption word.
    unsafe fn enter_preemption();

    /// Reads the selected preemption word for a single observation.
    ///
    /// # Safety
    ///
    /// The local CPU area must be installed with a live preemption word.
    unsafe fn read_preemption_state() -> u32;

    /// Returns the selected preemption-word address.
    ///
    /// # Safety
    ///
    /// The caller must retain positive preemption depth until the last use.
    unsafe fn current_preemption_word() -> NonNull<u32>;

    /// Replaces the selected word if its current value equals `current`.
    ///
    /// # Safety
    ///
    /// The caller must retain positive depth until the operation completes.
    unsafe fn compare_exchange_preemption_state(current: u32, next: u32) -> bool;

    /// Consumes one nested depth, retaining the pending bit and a positive depth.
    ///
    /// # Safety
    ///
    /// The caller must own a nested preemption depth greater than one.
    unsafe fn decrement_preemption_state();
}

/// Memory layout of a task's kernel TLS image and thread control block.
#[derive(Clone, Copy, Debug)]
pub struct KernelTlsBlockLayout {
    /// Size and alignment of the complete owning allocation.
    pub allocation: core::alloc::Layout,
    /// Offset of the static TLS image from the start of the allocation.
    pub image_offset: usize,
    /// Offset of the processor thread pointer from the start of the allocation.
    pub thread_pointer_offset: usize,
}

/// Target TLS ABI used when the kernel allocates a task's TLS storage.
///
/// # Safety
/// The provider must agree with the compiler's TLS model and the platform
/// linker script. Initialization must only access the supplied allocation.
#[trait_ffi::def_extern_trait(mod_path = "arch::local")]
pub unsafe trait KernelTlsBlock {
    /// Lays out an allocation that contains the entire linked TLS image.
    fn layout(image_size: usize) -> Option<KernelTlsBlockLayout>;

    /// Initializes the target's thread control block.
    ///
    /// # Safety
    /// The caller must supply a uniquely owned, writable allocation with the
    /// exact layout returned by `layout` for this kernel TLS image.
    unsafe fn initialize_thread_control_block(base: NonNull<u8>, layout: KernelTlsBlockLayout);
}
