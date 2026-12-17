//! Atomic types for targets without native 64-bit atomics.
//!
//! On targets with `target_has_atomic = "64"`, this re-exports `core`.
//! On RV32, `portable-atomic` provides the 64-bit atomics; the fallback
//! implementation is selected by exactly one of `single-core` or `smp`.

#![no_std]

#[cfg(target_has_atomic = "64")]
pub use core::sync::atomic::*;
#[cfg(not(target_has_atomic = "64"))]
pub use core::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI16, AtomicI32, AtomicIsize, AtomicPtr, AtomicU8, AtomicU16,
    AtomicU32, AtomicUsize, Ordering, compiler_fence, fence,
};

#[cfg(not(target_has_atomic = "64"))]
pub use portable_atomic::{AtomicI64, AtomicU64};

#[cfg(all(feature = "single-core", feature = "smp"))]
compile_error!("ax-atomic features `single-core` and `smp` are mutually exclusive");

#[cfg(all(
    not(target_has_atomic = "64"),
    not(feature = "single-core"),
    not(feature = "smp"),
    not(feature = "fallback")
))]
compile_error!(
    "on targets without native 64-bit atomics, enable `single-core`, `smp`, or `fallback`"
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
