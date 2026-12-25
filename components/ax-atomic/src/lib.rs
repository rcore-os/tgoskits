//! Atomic types for targets without native 64-bit atomics.
//!
//! On targets with `target_has_atomic = "64"`, this re-exports `core`.
//! On hosted Linux/Android targets, `portable-atomic` provides the lock-based
//! fallback. On bare-metal targets, `portable-atomic` provides the 64-bit
//! atomics; the implementation is selected by exactly one of `single-core` or
//! `smp`, either through the corresponding Cargo feature or the equivalent
//! `portable_atomic_unsafe_assume_*` cfgs injected by axbuild. The RISC-V
//! 32-bit Linux-ABI std target used by ArceOS (`riscv32gc-unknown-linux-musl`)
//! executes in S-mode, so its 64-bit atomics mask S-mode interrupts instead of
//! using the hosted seqlock fallback (which is not interrupt-safe).

#![no_std]

#[cfg(target_has_atomic = "64")]
pub use core::sync::atomic::*;
#[cfg(not(target_has_atomic = "64"))]
pub use core::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI16, AtomicI32, AtomicIsize, AtomicPtr, AtomicU8, AtomicU16,
    AtomicU32, AtomicUsize, Ordering, compiler_fence, fence,
};

#[cfg(all(
    not(target_has_atomic = "64"),
    not(any(target_os = "linux", target_os = "android"))
))]
pub use ax_atomic_bare::*;
#[cfg(all(
    not(target_has_atomic = "64"),
    any(target_os = "linux", target_os = "android"),
    not(all(
        target_os = "linux",
        target_env = "musl",
        target_arch = "riscv32",
        ax_atomic_riscv32_smode
    ))
))]
pub use portable_atomic::*;
#[cfg(all(
    not(target_has_atomic = "64"),
    target_os = "linux",
    target_env = "musl",
    target_arch = "riscv32",
    ax_atomic_riscv32_smode
))]
mod riscv32_smode;
#[cfg(all(
    not(target_has_atomic = "64"),
    target_os = "linux",
    target_env = "musl",
    target_arch = "riscv32",
    ax_atomic_riscv32_smode
))]
pub use riscv32_smode::*;
#[cfg(all(
    ax_atomic_riscv32_smode,
    not(all(
        not(target_has_atomic = "64"),
        target_os = "linux",
        target_env = "musl",
        target_arch = "riscv32"
    ))
))]
compile_error!("`ax_atomic_riscv32_smode` is only valid on non-64-bit riscv32 Linux/musl targets");

#[cfg(all(feature = "single-core", feature = "smp"))]
compile_error!("ax-atomic features `single-core` and `smp` are mutually exclusive");

#[cfg(any(
    all(feature = "single-core", portable_atomic_unsafe_assume_privileged),
    all(feature = "smp", portable_atomic_unsafe_assume_single_core),
    all(
        portable_atomic_unsafe_assume_single_core,
        portable_atomic_unsafe_assume_privileged
    ),
))]
compile_error!("ax-atomic selects more than one bare-metal atomic backend");

#[cfg(all(
    not(target_has_atomic = "64"),
    any(target_os = "linux", target_os = "android"),
    not(feature = "fallback")
))]
compile_error!("on Linux/Android targets without native 64-bit atomics, enable `fallback`");

#[cfg(all(
    not(target_has_atomic = "64"),
    not(any(target_os = "linux", target_os = "android")),
    not(feature = "single-core"),
    not(feature = "smp"),
    not(feature = "fallback"),
    not(portable_atomic_unsafe_assume_single_core),
    not(portable_atomic_unsafe_assume_privileged)
))]
compile_error!(
    "on bare-metal targets without native 64-bit atomics, enable `smp` for multi-hart kernels, \
     `single-core` for single-hart kernels, or let axbuild select the backend"
);

/// Compatibility extension for atomic read-modify-write updates.
///
/// The native atomic types provide `try_update`; `portable-atomic` provides the
/// equivalent `fetch_update`. Keeping one name at the call sites avoids the
/// deprecated native alias while preserving rv32 support.
pub trait AtomicExt {
    /// Value stored by the atomic.
    type Value;

    /// Applies `f` until it returns a new value or observes a rejected value.
    fn try_update<F>(
        &self,
        success: Ordering,
        failure: Ordering,
        f: F,
    ) -> Result<Self::Value, Self::Value>
    where
        F: FnMut(Self::Value) -> Option<Self::Value>;
}

macro_rules! impl_atomic_ext_core {
    ($($atomic:ty => $value:ty),* $(,)?) => {
        $(
            impl AtomicExt for $atomic {
                type Value = $value;

                fn try_update<F>(
                    &self,
                    success: Ordering,
                    failure: Ordering,
                    f: F,
                ) -> Result<$value, $value>
                where
                    F: FnMut($value) -> Option<$value>,
                {
                    <$atomic>::try_update(self, success, failure, f)
                }
            }
        )*
    };
}

#[cfg(not(target_has_atomic = "64"))]
macro_rules! impl_atomic_ext_portable {
    ($($atomic:ty => $value:ty),* $(,)?) => {
        $(
            impl AtomicExt for $atomic {
                type Value = $value;

                fn try_update<F>(
                    &self,
                    success: Ordering,
                    failure: Ordering,
                    f: F,
                ) -> Result<$value, $value>
                where
                    F: FnMut($value) -> Option<$value>,
                {
                    <$atomic>::fetch_update(self, success, failure, f)
                }
            }
        )*
    };
}

#[cfg(target_has_atomic = "64")]
impl_atomic_ext_core! {
    AtomicBool => bool,
    AtomicU8 => u8,
    AtomicU16 => u16,
    AtomicU32 => u32,
    AtomicU64 => u64,
    AtomicUsize => usize,
    AtomicI8 => i8,
    AtomicI16 => i16,
    AtomicI32 => i32,
    AtomicI64 => i64,
    AtomicIsize => isize,
}

#[cfg(not(target_has_atomic = "64"))]
impl_atomic_ext_core! {
    AtomicBool => bool,
    AtomicU8 => u8,
    AtomicU16 => u16,
    AtomicU32 => u32,
    AtomicUsize => usize,
    AtomicI8 => i8,
    AtomicI16 => i16,
    AtomicI32 => i32,
    AtomicIsize => isize,
}

#[cfg(not(target_has_atomic = "64"))]
impl_atomic_ext_portable! {
    AtomicU64 => u64,
    AtomicI64 => i64,
}
