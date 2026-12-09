//! Atomic types for targets without native 64-bit atomics.
//!
//! On targets with `target_has_atomic = "64"`, this re-exports `core`.
//! On RV32, `portable-atomic` provides the 64-bit atomics; the fallback
//! implementation is selected by exactly one of `single-core` or `smp`.

#![no_std]

#[cfg(target_has_atomic = "64")]
pub use core::sync::atomic::*;

#[cfg(not(target_has_atomic = "64"))]
pub use portable_atomic::*;

#[cfg(all(feature = "single-core", feature = "smp"))]
compile_error!("ax-atomic features `single-core` and `smp` are mutually exclusive");

#[cfg(all(
    not(target_has_atomic = "64"),
    not(feature = "single-core"),
    not(feature = "smp")
))]
compile_error!("on targets without native 64-bit atomics, enable `single-core` or `smp`");
