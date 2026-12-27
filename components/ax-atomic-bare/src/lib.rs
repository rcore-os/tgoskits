//! Bare-metal portable-atomic backend used by `ax-atomic`.
//!
//! Hosted Linux/Android targets are handled directly by `ax-atomic`, so this
//! crate only has to re-export `core` on targets with native 64-bit atomics and
//! `portable-atomic` elsewhere.

#![no_std]

#[cfg(target_has_atomic = "64")]
pub use core::sync::atomic::*;

#[cfg(not(target_has_atomic = "64"))]
pub use portable_atomic::*;
