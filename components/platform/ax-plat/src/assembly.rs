//! Required board interfaces and their final-image binding.

macro_rules! define_platform {
    ($($(#[$doc:meta])* $component:ident: $module:ident::$interface:ident),+ $(,)?) => {
        /// Selects the required board interfaces for a machine.
        ///
        /// This trait does not export anything by itself. In the final image,
        /// use [`#[platform::export]`](crate::export) on the concrete implementation.
        /// Architecture backends and optional capabilities are bound separately.
        ///
        /// A selection with missing interfaces cannot be exported:
        ///
        /// ```compile_fail,E0046
        /// use ax_plat as platform;
        ///
        /// struct Incomplete;
        ///
        /// #[platform::export]
        /// impl platform::Platform for Incomplete {}
        /// ```
        ///
        /// An implementation of one interface cannot stand in for another:
        ///
        /// ```compile_fail,E0277
        /// use ax_plat::Platform;
        /// use core::marker::PhantomData;
        ///
        /// struct WrongConsole<P>(PhantomData<P>);
        /// impl<P: Platform> Platform for WrongConsole<P> {
        ///     type Boot = P::Boot;
        ///     type Memory = P::Memory;
        ///     type Console = P::Boot;
        ///     type Timer = P::Timer;
        ///     type Interrupts = P::Interrupts;
        ///     type Power = P::Power;
        ///     type CpuTopology = P::CpuTopology;
        ///     type Initialization = P::Initialization;
        ///     type Info = P::Info;
        /// }
        /// ```
        pub trait Platform {
            $(
                $(#[$doc])*
                type $component: crate::$module::$interface;
            )+
        }

        #[doc(hidden)]
        #[macro_export]
        macro_rules! __ax_plat_export_platform {
            (@export $machine:ty) => {
                $crate::__ax_plat_claim_unique_assembly!();

                $(
                    $crate::$module::$interface!(@bind <$machine as $crate::Platform>::$component);
                )+

                // SAFETY: each required interface is bound immediately above,
                // selecting precisely the providers in this machine's impl.
                unsafe impl $crate::ExportedPlatform for $machine {}
            };
        }

        // This travels in the macro namespace with `Platform` in the type
        // namespace. A consumer need not depend directly on the defining crate.
        #[doc(hidden)]
        pub use __ax_plat_export_platform as Platform;
    };
}

define_platform! {
    /// Boot metadata and resources.
    Boot: boot::BootIf,
    /// Physical memory and address layout.
    Memory: mem::MemIf,
    /// Early console and runtime handoff.
    Console: console::ConsoleIf,
    /// Clock and timer operations.
    Timer: time::TimeIf,
    /// Interrupt controller operations.
    Interrupts: irq::IrqIf,
    /// CPU bring-up and system power operations.
    Power: power::PowerIf,
    /// CPU identity and topology.
    CpuTopology: cpu::CpuTopologyIf,
    /// Platform initialization.
    Initialization: init::InitIf,
    /// Platform identity.
    Info: platform::PlatformInfoIf,
}

/// Claims the single assembly for this image. Used by the `Platform` export.
///
/// Separate modules in the same crate do not get independent claims:
///
/// ```compile_fail,E0428
/// mod first {
///     ax_plat::__ax_plat_claim_unique_assembly!();
/// }
/// mod second {
///     ax_plat::__ax_plat_claim_unique_assembly!();
/// }
/// ```
#[doc(hidden)]
#[macro_export]
macro_rules! __ax_plat_claim_unique_assembly {
    () => {
        // The crate root is shared by all modules, including the invocation
        // sites of unrelated concrete machines.
        #[doc(hidden)]
        #[macro_export]
        macro_rules! __ax_plat_only_one_platform_assembly_per_crate {
            () => {};
        }

        const _: () = {
            // Bindings pulled from separate crates also compete for this symbol.
            #[unsafe(export_name = "__ax_plat_only_one_platform_assembly_per_image")]
            static ASSEMBLY: u8 = 0;
        };
    };
}

/// A machine whose required interfaces have been statically exported.
///
/// Implement [`Platform`] with [`#[platform::export]`](crate::export) to get
/// this credential. An ordinary `Platform` implementation is not sufficient.
///
/// ```compile_fail,E0277
/// use ax_plat::{ExportedPlatform, Platform};
/// use core::marker::PhantomData;
///
/// struct LocalSelection<P>(PhantomData<P>);
/// impl<P: Platform> Platform for LocalSelection<P> {
///     type Boot = P::Boot;
///     type Memory = P::Memory;
///     type Console = P::Console;
///     type Timer = P::Timer;
///     type Interrupts = P::Interrupts;
///     type Power = P::Power;
///     type CpuTopology = P::CpuTopology;
///     type Initialization = P::Initialization;
///     type Info = P::Info;
/// }
///
/// fn require_exported<P: ExportedPlatform>() {}
/// fn wrong_machine<P: ExportedPlatform>() {
///     require_exported::<LocalSelection<P>>();
/// }
/// ```
///
/// # Safety
///
/// The final image must bind each required interface exactly once, to the
/// corresponding provider in `Self`'s [`Platform`] implementation. Do not
/// implement this trait manually.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an exported platform",
    label = "this machine has no platform export",
    note = "use #[platform::export] on its concrete Platform implementation"
)]
pub unsafe trait ExportedPlatform: Platform {}
