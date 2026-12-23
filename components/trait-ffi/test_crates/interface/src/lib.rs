//! Interfaces compiled independently of the provider and caller.
#![no_std]
#![feature(linkage)]

pub use renamed_ffi::impl_extern_trait;

/// Shared scalar type passed through the generated FFI wrappers.
pub type Sample = u16;

/// Test interface namespace for the generated `Clock` interface.
pub mod platform {
    /// Local scalar type used in time and array conversions.
    pub type Local = u8;
    /// Number of bytes in arrays exchanged by the `Clock` interface.
    pub const WIDTH: usize = 2;
    // The method exists only without `extra`; with `extra`, its type is also
    // absent so incorrectly re-evaluating cfg_attr cannot compile silently.
    #[cfg(not(feature = "extra"))]
    /// Type present only without `extra`, used to test cfg propagation.
    pub struct MissingType;
    use core::time::Duration;

    /// Clock interface exercising configuration-dependent generated methods.
    #[renamed_ffi::def_extern_trait(mod_path = "platform")]
    pub trait Clock {
        /// Method disabled by `cfg_attr` when `extra` is enabled.
        #[cfg_attr(feature = "extra", cfg_attr(all(), cfg(any())))]
        fn disabled_by_cfg_attr(_: MissingType);
        /// Default method disabled by `cfg_attr` when `extra` is disabled.
        #[cfg_attr(not(feature = "extra"), cfg(any()))]
        fn conditional_default() -> u64 {
            77
        }
        /// Returns the current clock tick count.
        fn ticks() -> u64;
        /// Converts a shared `super::Sample` into this platform's `Local` type.
        fn relative(value: super::Sample) -> self::Local {
            value as self::Local
        }
        /// Returns `value` unchanged and exercises array-width type resolution.
        fn array(value: [u8; self::WIDTH]) -> [u8; self::WIDTH] {
            value
        }
        /// Converts the current `ticks()` value into a duration.
        fn elapsed() -> Duration {
            Duration::from_nanos(Self::ticks())
        }
        #[cfg(feature = "extra")]
        /// Method compiled only when the `extra` feature is enabled.
        fn extra() -> u64 {
            99
        }
    }
}

/// Additional interface namespace verifying generated module paths.
pub mod other {
    /// Minimal clock interface used to verify generated module paths.
    #[renamed_ffi::def_extern_trait(mod_path = "other")]
    pub trait Clock {
        /// Returns the current clock tick count.
        fn ticks() -> u64;
    }
}

/// Weakly bound clock interface with default implementations for link-time fallbacks.
#[renamed_ffi::def_extern_trait(weak_default)]
pub trait WeakClock {
    /// Returns the base tick value, defaulting to `1`.
    fn base() -> u64 {
        1
    }
    /// Returns `base() + 1`.
    fn derived() -> u64 {
        Self::base() + 1
    }
}
