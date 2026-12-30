//! Atomic types for targets without native 64-bit atomics.
//!
//! On targets with `target_has_atomic = "64"`, this re-exports `core`.
//! Hosted Linux/Android targets without native 64-bit atomics use the
//! `portable-atomic` lock-based fallback. Bare RISC-V 32 kernels and the ArceOS
//! `riscv32gc-unknown-linux-musl` S-mode image are selected by the single
//! `ax_atomic_mode` cfg emitted by axbuild from the final image configuration;
//! they mask interrupts around each 64-bit access instead of using the hosted
//! seqlock fallback. Missing or unsupported modes are rejected.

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
    any(target_os = "linux", target_os = "android"),
    not(all(
        target_os = "linux",
        target_env = "musl",
        target_arch = "riscv32",
        ax_atomic_mode = "arceos_rv32_musl_s_single"
    ))
))]
pub use portable_atomic::*;

#[cfg(all(
    not(target_has_atomic = "64"),
    target_os = "linux",
    target_env = "musl",
    target_arch = "riscv32",
    ax_atomic_mode = "arceos_rv32_musl_s_single"
))]
mod riscv32_smode;
#[cfg(all(
    not(target_has_atomic = "64"),
    target_os = "linux",
    target_env = "musl",
    target_arch = "riscv32",
    ax_atomic_mode = "arceos_rv32_musl_s_single"
))]
pub use riscv32_smode::*;

#[cfg(all(
    not(target_has_atomic = "64"),
    not(any(target_os = "linux", target_os = "android")),
    target_arch = "riscv32",
    any(ax_atomic_mode = "bare_s_single", ax_atomic_mode = "bare_m_single")
))]
mod riscv32_smode;
#[cfg(all(
    not(target_has_atomic = "64"),
    not(any(target_os = "linux", target_os = "android")),
    target_arch = "riscv32",
    any(ax_atomic_mode = "bare_s_single", ax_atomic_mode = "bare_m_single")
))]
pub use riscv32_smode::*;

#[cfg(all(
    any(
        ax_atomic_mode = "bare_m_single",
        ax_atomic_mode = "bare_s_single",
        ax_atomic_mode = "bare_m_smp",
        ax_atomic_mode = "bare_s_smp",
        ax_atomic_mode = "arceos_rv32_musl_s_single"
    ),
    target_has_atomic = "64"
))]
compile_error!("`ax_atomic_mode` must not be set on targets with native 64-bit atomics");

#[cfg(all(ax_atomic_mode = "bare_m_single", ax_atomic_mode = "bare_s_single"))]
compile_error!(
    "`ax_atomic_mode` must select exactly one bare single-hart mode: `bare_m_single` and \
     `bare_s_single` are mutually exclusive"
);

#[cfg(all(
    not(target_has_atomic = "64"),
    any(ax_atomic_mode = "bare_m_smp", ax_atomic_mode = "bare_s_smp")
))]
compile_error!(
    "multi-hart `ax_atomic_mode` values are not supported in this change and cannot be selected \
     implicitly"
);

#[cfg(all(
    ax_atomic_mode = "arceos_rv32_musl_s_single",
    not(all(
        not(target_has_atomic = "64"),
        target_os = "linux",
        target_env = "musl",
        target_arch = "riscv32"
    ))
))]
compile_error!(
    "`arceos_rv32_musl_s_single` is only valid on non-64-bit riscv32 Linux/musl targets"
);

#[cfg(all(
    not(target_has_atomic = "64"),
    any(target_os = "linux", target_os = "android"),
    any(ax_atomic_mode = "bare_m_single", ax_atomic_mode = "bare_s_single")
))]
compile_error!("bare single-hart atomic modes are only valid on bare-metal targets");

#[cfg(all(
    not(target_has_atomic = "64"),
    not(any(target_os = "linux", target_os = "android")),
    any(ax_atomic_mode = "bare_m_single", ax_atomic_mode = "bare_s_single"),
    not(target_arch = "riscv32")
))]
compile_error!("bare single-hart atomic modes are only supported on RISC-V 32");

#[cfg(all(
    not(target_has_atomic = "64"),
    not(any(target_os = "linux", target_os = "android")),
    not(any(
        ax_atomic_mode = "bare_m_single",
        ax_atomic_mode = "bare_s_single",
        ax_atomic_mode = "bare_m_smp",
        ax_atomic_mode = "bare_s_smp",
        ax_atomic_mode = "arceos_rv32_musl_s_single"
    ))
))]
compile_error!(
    "bare-metal targets without native 64-bit atomics require axbuild to pass `--cfg \
     ax_atomic_mode=\"bare_m_single\"` or `\"bare_s_single\"` from the declared `riscv_privilege`"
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

macro_rules! impl_atomic_ext {
    ($update:ident; $($atomic:ty => $value:ty),* $(,)?) => {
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
                    <$atomic>::$update(self, success, failure, f)
                }
            }
        )*
    };
}

// The 8/16/32/pointer-width atomics are always `core` types, which provide
// `try_update`; only the 64-bit types fall back to `fetch_update` backends.
impl_atomic_ext! {
    try_update;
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

#[cfg(target_has_atomic = "64")]
impl_atomic_ext! {
    try_update;
    AtomicU64 => u64,
    AtomicI64 => i64,
}

#[cfg(not(target_has_atomic = "64"))]
impl_atomic_ext! {
    fetch_update;
    AtomicU64 => u64,
    AtomicI64 => i64,
}
