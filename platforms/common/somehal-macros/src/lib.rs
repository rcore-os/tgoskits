//! Procedural macros for declaring `somehal` primary and secondary entry points.

use proc_macro::TokenStream;

mod _entry;

/// Attribute to declare the entry point of the program
///
/// **IMPORTANT**: This attribute must appear exactly *once* in the dependency graph. Also, if you
/// are using Rust 1.30 the attribute must be used on a reachable item (i.e. there must be no
/// private modules between the item and the root of the crate); if the item is in the root of the
/// crate you'll be fine. This reachability restriction doesn't apply to Rust 1.31 and newer releases.
///
/// The specified function will be called by the reset handler *after* RAM has been initialized.
/// If present, the FPU will also be enabled before the function is called.
///
/// The annotated function may be either `fn() -> !` or `unsafe fn() -> !`.
///
/// Pass the identifier of a type that implements `somehal::KernelOp`.
/// Before running the function body, the macro initializes the per-CPU
/// areas, receives the early console, and installs `KernelOp`.
///
/// The function body must bind the primary CPU's local area and then call
/// `somehal::initialize_boot_resources()` while local IRQs are still masked.
/// Receive the resources before taking over boot memory or using them.
///
/// # Safety
///
/// The macro exports `__someboot_main` as `unsafe extern "C" fn() -> !`.
/// Someboot enters it once on the primary CPU, on its final mapped stack, with
/// local IRQs masked and before starting any secondary CPU.
///
/// # Examples
///
/// ```ignore
/// use platform::{Kernel, start_kernel};
/// use somehal::KernelOp;
///
/// #[somehal::entry(Kernel)]
/// fn main() -> ! {
///     let cpu_idx = somehal::smp::early_current_cpu_idx();
///     let cpu = somehal::setup::cpu_index(cpu_idx).expect("missing boot CPU area");
///     Kernel.bind_current_cpu(cpu).expect("failed to bind boot CPU");
///     // SAFETY: the primary is bound and IRQs remain masked.
///     unsafe { somehal::initialize_boot_resources() };
///     start_kernel()
/// }
/// ```
#[proc_macro_attribute]
pub fn entry(args: TokenStream, input: TokenStream) -> TokenStream {
    _entry::entry(args, input, "__someboot_main")
}

/// Declares the platform's secondary boot entry.
///
/// The annotated function takes no parameters and can refer to its boot
/// record as `meta`. It may return `()` or diverge with `-> !`. If it returns,
/// someboot parks the secondary CPU.
///
/// # Safety
///
/// Call the exported `__someboot_secondary` entry once on the target
/// CPU with paging enabled, a mapped boot stack, local IRQs masked, and a
/// reference to that CPU's finalized boot record.
#[proc_macro_attribute]
pub fn someboot_secondary_entry(args: TokenStream, input: TokenStream) -> TokenStream {
    _entry::entry_secondary(args, input, true)
}

/// Declares the kernel continuation of the platform's secondary entry.
///
/// The annotated function takes no parameters and can refer to its boot
/// record as `meta`. It may return `()` or diverge with `-> !`.
///
/// # Safety
///
/// Call the exported `__somehal_secondary` entry once on the target CPU after
/// release, CPU-local binding and setup of its runtime page table
/// and boot IRQs. The caller keeps local IRQs masked and passes its boot record.
#[proc_macro_attribute]
pub fn somehal_secondary_entry(args: TokenStream, input: TokenStream) -> TokenStream {
    _entry::entry_secondary(args, input, false)
}
