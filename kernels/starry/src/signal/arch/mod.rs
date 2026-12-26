//! Selects the architecture signal-frame implementation and exposes the
//! common signal-return trampoline entry point.

cfg_if::cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        mod x86_64;
        pub use self::x86_64::*;
    } else if #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))] {
        mod riscv;
        pub use self::riscv::*;
    } else if #[cfg(target_arch = "aarch64")]{
        mod aarch64;
        pub use self::aarch64::*;
    } else if #[cfg(target_arch = "loongarch64")] {
        mod loongarch64;
        pub use self::loongarch64::*;
    } else {
        compile_error!("Unsupported architecture");
    }
}

/// Placeholder FPU snapshot for architectures without dedicated signal-frame
/// FPU state.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[derive(Default)]
pub struct SignalFpState;

/// Restored FPU state placeholder for architectures without dedicated
/// signal-frame FPU state.
///
/// This placeholder type is always `()`.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub type SignalFpRestore = ();

/// Returns the entry address of the architecture signal-return trampoline.
///
/// User signal handlers return through this code so the kernel can restore the
/// interrupted context.
pub fn signal_trampoline_address() -> usize {
    unsafe extern "C" {
        safe static signal_trampoline: [u8; 0];
    }

    signal_trampoline.as_ptr() as usize
}

mod frame;
pub use frame::NativeSignalFrame;
